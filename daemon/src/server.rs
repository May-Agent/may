//! The daemon's API server: state construction, background workers, and
//! the REST/SSE router every client (TUI, oneshot, web UI) talks to.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
#[cfg(feature = "ui")]
use skyzen::EmbeddedStaticDir;
use skyzen::Result as SkyResult;
use skyzen::middleware::CompressionMiddleware;
use skyzen::routing::{CreateRouteNode, Route, Router};
use skyzen::utils::{Json, State};

use crate::config::MayConfig;
use crate::mcp::McpManager;
use crate::models::fetch_all_models;
use aither_models::lookup as lookup_model_info;

use super::error::internal_error;
use super::state::{AskUserApprover, DaemonState, WorkspaceApprover, tool_dispatch_channels};
use super::types::{
    ApiHealth, ModelInfoItem, ModelsResponse, ProviderModelsItem, ProviderModelsResponse,
    RequestLogCacheSummary, RequestLogEntry, RequestLogsResponse,
};

/// Applies the configured remote access, once the daemon listens on TCP.
///
/// # Errors
/// Fails when the profiles cannot be read.
pub async fn sync_remote_access(state: &DaemonState) -> anyhow::Result<()> {
    super::remote_access::sync_remote_access_from_state(state)
        .await
        .context("failed to sync remote access state")
}

#[cfg(feature = "ui")]
static WEB_UI_DIST: include_dir::Dir<'static> =
    skyzen::embed_dir!("$CARGO_MANIFEST_DIR/../web-ui/dist");

/// HTTP server mode selected by the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonMode {
    /// Serve the REST API plus the embedded web UI.
    Ui,
    /// Serve the REST API only.
    Rest,
}

impl DaemonMode {
    #[cfg(not(feature = "ui"))]
    fn ensure_supported(self) -> anyhow::Result<()> {
        match self {
            Self::Rest => Ok(()),
            Self::Ui => Err(anyhow!(
                "`may gui` requires the `ui` cargo feature; use `may rest` for the REST API server"
            )),
        }
    }
}

/// A started server: shared state with its background work running, and
/// the router that serves it.
pub struct StartedDaemon {
    /// Shared server state.
    pub state: Arc<DaemonState>,
    /// Router serving the API (and the web UI when embedded) on the unix
    /// socket, whose file mode is its access control.
    pub socket_router: Router,
    /// The same routes for loopback TCP binds, admitting only loopback
    /// `Host` and `Origin` headers.
    pub loopback_router: Router,
    /// The same routes behind the identity layer, for the remote listener
    /// `tailscale serve` targets.
    pub remote_router: Router,
    /// The same routes behind an identity layer accepting the peer's
    /// `WhoIs`-resolved login, for non-loopback TCP binds (`--host` and
    /// `[daemon] listen`), answering only requests addressed to the node.
    pub direct_router: Router,
    /// This machine's cloud home record, when a fronting daemon bootstrapped
    /// it: the remote listener binds its port.
    pub cloud_home: Option<crate::cloud::home::CloudHome>,
    /// The webhook routes alone, for the public listener Tailscale Funnel
    /// targets. It holds no other route.
    pub webhook_router: Router,
}

impl std::fmt::Debug for StartedDaemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartedDaemon").finish_non_exhaustive()
    }
}

/// Builds the server state, starts its background work (scheduler, title
/// worker, tool dispatchers, auto-archive, container auto-stop, remote
/// access) and returns the router to serve.
///
/// After an unexpected exit of the previous daemon, it ends every process
/// the exited one left in its process session, and the sessions it
/// interrupted are told (see [`super::chat::restart_interrupted_sessions`]).
///
/// # Errors
/// Fails when configuration, persistence or a required service cannot be
/// initialized.
pub async fn start(
    mode: DaemonMode,
    process_session: super::process_session::ProcessSession,
) -> anyhow::Result<StartedDaemon> {
    #[cfg(not(feature = "ui"))]
    mode.ensure_supported()?;

    let may_dir = MayConfig::may_dir().context("Failed to resolve ~/.may")?;
    crate::session::ensure_private_dir_async(&may_dir)
        .await
        .with_context(|| format!("Failed to secure {}", may_dir.display()))?;

    let mcp_manager = McpManager::load()
        .await
        .context("failed to load MCP config")?;
    // Note: MCP connection is deferred until the service is spawned.
    // The McpService handles connection internally, avoiding startup blocking.

    let (tool_dispatchers, tool_queues) = tool_dispatch_channels();

    // Starting the monitor waits for the OS's first reachability report, so it
    // runs alongside loading the config.
    let (connectivity, config) = futures_lite::future::zip(
        blocking::unblock(aither_connectivity::Connectivity::start),
        MayConfig::load(),
    )
    .await;
    let connectivity = connectivity.context("failed to start the connectivity monitor")?;
    let config = config.context("Failed to load config")?;
    let live_config = Arc::new(arc_swap::ArcSwap::from_pointee(config.clone()));
    let tool_distribution = Arc::new(
        crate::tools::embedded_distribution().context("embedded tool distribution is invalid")?,
    );

    // Container runtime detection runs asynchronously after the daemon starts
    // so probing an inactive socket or managed Podman never delays local client
    // connections; container sessions and tasks also resolve on demand.
    let container_manager = Arc::new(arc_swap::ArcSwapOption::empty());

    // Capacity must be high enough that a slow SSE client cannot block the
    // browser actor's hot path; lifecycle events are small and high-volume
    // during Chrome boot / page navigations.
    let (browser_lifecycle_tx, _) = tokio::sync::broadcast::channel(256);

    // Initialize the May-managed browser runtime only when the feature is
    // enabled; provisioning is deferred to the first browser start.
    let browser_manager = if config.browser.enabled {
        tracing::info!(backend = ?config.browser.backend, "Browser integration enabled");
        match crate::container::browser::BrowserManager::new(
            config.browser.clone(),
            may_dir.clone(),
            crate::container::browser::BrowserLifecyclePublisher::new(browser_lifecycle_tx.clone()),
            config.stream.codec,
        ) {
            Ok(manager) => Some(Arc::new(manager)),
            Err(error) => {
                tracing::error!("Failed to initialize browser manager: {error}");
                None
            }
        }
    } else {
        None
    };

    let (_session_store, db_for_archive, default_profile_id) =
        crate::session::initialize_session_persistence(&may_dir).await?;
    let previous_daemon = db_for_archive
        .record_daemon_start(process_session.id())
        .await
        .context("failed to record the daemon's start")?;
    if let crate::db::PreviousDaemon::Exited {
        process_session: exited,
    } = previous_daemon
    {
        let killed = blocking::unblock(move || super::process_session::end_exited_session(exited))
            .await
            .context("failed to end the processes of the daemon that exited unexpectedly")?;
        tracing::warn!(
            killed,
            "the previous daemon exited unexpectedly; ended the processes it left"
        );
    }
    let (title_generation_queue, title_generation_rx) = crate::state::TitleGenerationQueue::new();
    let ui_event_bus = crate::ui_event_bus::UiEventBus::new();
    let (session_change_tx, session_change_rx) = async_channel::unbounded();
    ui_event_bus.set_session_changes(session_change_tx.clone());
    // Request handlers acquire runs from outside the tokio runtime, so the
    // lease tasks are spawned on its handle.
    let lease_handle = tokio::runtime::Handle::current();
    let runtime_service = Arc::new(
        crate::session::SessionRuntimeService::new(
            db_for_archive.clone(),
            ui_event_bus.clone(),
            crate::session::MayHomePaths::new(may_dir.clone()),
        )
        .with_spawner(Arc::new(move |task| {
            lease_handle.spawn(task);
        })),
    );
    recover_persisted_runs_after_restart(&runtime_service, &db_for_archive, previous_daemon)
        .await?;
    let remote_access_manager = Arc::new(super::remote_access::RemoteAccessManager::new(
        ui_event_bus.clone(),
    ));
    let permission_approver =
        crate::agent::PermissionApprover::new().with_runtime_service(runtime_service.clone());
    let workspace_approver = WorkspaceApprover::new()
        .with_runtime_service(runtime_service.clone())
        .with_may_dir(may_dir.clone());
    let ask_user_approver = AskUserApprover::new()
        .with_runtime_service(runtime_service.clone())
        .with_secret_store(crate::secrets::SecretStore::new(&may_dir));

    // A cloud home's fronting daemon pushes its providers once this daemon
    // serves; until then there are none.
    let pushed_providers = crate::cloud::access::PushedProviders::default();
    // Initialize Web Push notification manager
    let notification_manager =
        crate::notification::NotificationManager::new(&may_dir, db_for_archive.clone())
            .await
            .map_err(|e| anyhow!("failed to initialize web push notifications: {e}"))?;
    let notification_manager = Arc::new(notification_manager);
    tracing::info!("Web Push notifications enabled");
    let notification_service = Arc::new(crate::notification::NotificationService::new(
        db_for_archive.clone(),
        notification_manager.clone(),
        ui_event_bus.clone(),
    ));
    notification_service
        .redeliver_pending()
        .await
        .map_err(|e| anyhow!(e.to_string()))?;
    let job_server = crate::jobserver::JobServer::start(&may_dir, config.sandbox.job_pool_size())
        .await
        .context("failed to create the jobserver pool")?;
    // Prompts that task runs store for their sessions or resident bots;
    // dispatched once the daemon state exists.
    let (task_wake_tx, task_wake_rx) = async_channel::unbounded::<String>();
    let (task_bot_wake_tx, task_bot_wake_rx) = async_channel::unbounded::<String>();
    let session_prompts =
        crate::task_wake::SessionPrompts::new(runtime_service.clone(), task_wake_tx).with_bot_wake(
            Arc::new(move |bot_id: &str| {
                let _ = task_bot_wake_tx.try_send(bot_id.to_string());
            }),
        );
    let task_runtime = crate::scheduler::TaskRuntime::load(
        db_for_archive.clone(),
        may_dir.clone(),
        tool_distribution.clone(),
    )
    .await
    .context("failed to load task runtime state")?
    .with_notifier(notification_service.clone())
    .with_ui_event_bus(ui_event_bus.clone())
    .with_network_policy(&config.preferences.network_policy)
    .map_err(|error| anyhow!(error))?
    .with_connectivity(connectivity.clone())
    .with_job_server(job_server.clone())
    .with_session_prompts(session_prompts.clone())
    .with_shared_container_manager(container_manager.clone());
    let task_runtime = Arc::new(task_runtime);
    let container_prepare = super::state::ContainerPrepareTracker::new(ui_event_bus.clone());
    let (search_index_wake_tx, search_index_wake) = async_channel::bounded(1);

    let live_limits = crate::agent::LiveLimits::of(&config);
    let forge_auth = crate::forge::LiveForgeAuth::new(&config);
    let config = live_config;
    // Each extraction resolves its models when it runs, so a model
    // configured or pushed later is used.
    let memory_processor = Some(crate::memory::MemoryProcessor::new(
        db_for_archive.clone(),
        crate::memory::MemoryModels::new(
            config.clone(),
            pushed_providers.clone(),
            crate::secrets::SecretRedactor::new(&may_dir),
        ),
    ));
    let cloud_sessions = Arc::new(
        super::cloud_sessions::CloudSessions::load(
            db_for_archive.clone(),
            super::cloud_sessions::GitHubCloud::new(forge_auth.clone()),
            config.clone(),
            ui_event_bus.clone(),
        )
        .await
        .context("failed to read the cloud sessions")?,
    );
    let acp_host = Arc::new(crate::agent::acp_subagent::AcpHosts::new(
        config.clone(),
        crate::session::MayHomePaths::new(may_dir.clone()),
        tokio::runtime::Handle::current(),
    ));

    let cloud_home = crate::cloud::home::CloudHome::load(&may_dir)
        .context("failed to read the cloud home record")?;
    let cloud_home_bridge = super::cloud_home::CloudHomeBridge::new(cloud_home.is_some());

    let (bot_events_tx, _) = tokio::sync::broadcast::channel::<may_protocol::bot::BotSseEvent>(256);
    let sleep_state = Arc::new(crate::sleep::SleepState::load(
        &may_dir,
        ui_event_bus.clone(),
        db_for_archive.clone(),
    ));
    let services =
        crate::terminal_commands::SharedServices::new(&may_dir).with_forge_auth(forge_auth.clone());
    let bot_session_bridge = Arc::new(super::bots::DaemonSessionBridge::new());
    let bot_model_factory = Arc::new(super::bots::DaemonBotModelFactory::new(
        config.clone(),
        pushed_providers.clone(),
        may_dir.clone(),
    ));
    let bot_curator_factory = Arc::new(super::bots::DaemonCuratorFactory::new(
        db_for_archive.clone(),
        may_dir.clone(),
        tool_distribution.clone(),
        (*bot_model_factory).clone(),
    ));
    let tool_environments = crate::agent::ToolEnvironmentCache::spawn();
    let bot_delegate_runner =
        super::bots::build_daemon_delegate_runner(super::bots::DelegateConfig {
            db: db_for_archive.clone(),
            may_dir: may_dir.clone(),
            config: config.clone(),
            pushed_providers: pushed_providers.clone(),
            permission_approver: permission_approver.clone(),
            limits: live_limits.clone(),
            connectivity: connectivity.clone(),
            job_server: job_server.clone(),
            tool_environments: tool_environments.clone(),
            tool_distribution: tool_distribution.clone(),
            services: services.clone(),
            browser_broker: Some(tool_dispatchers.browser.clone()),
        });
    let bot_service = crate::bot::BotService::new(crate::bot::BotServiceDeps {
        db: db_for_archive.clone(),
        may_dir: may_dir.clone(),
        model_factory: bot_model_factory,
        curator_factory: bot_curator_factory,
        delegate_runner: bot_delegate_runner,
        search_backend: crate::repo_search::RepoSearchCollections::new(
            services.repo_search.clone(),
        ),
        sessions: bot_session_bridge.clone(),
        runtime_service: Some(runtime_service.clone()),
        notifications: Some(notification_service.clone()),
        sleep: Some(sleep_state.clone()),
        ui_event_bus: ui_event_bus.clone(),
        publish_event: {
            let tx = bot_events_tx.clone();
            Arc::new(move |event| {
                let _ = tx.send(event);
            })
        },
    });
    services.set_bot_approvals(bot_service.approvals());
    {
        let bot_service_wake = bot_service.clone();
        tokio::spawn(async move {
            while let Ok(bot_id) = task_bot_wake_rx.recv().await {
                bot_service_wake.wake_bot(&bot_id);
            }
        });
    }

    let state = Arc::new(DaemonState {
        acp_host,
        tokio_handle: tokio::runtime::Handle::current(),
        db: db_for_archive.clone(),
        github_api: crate::pr::PrContext::default_github_api(forge_auth.clone()),
        forge_auth: forge_auth.clone(),
        forge_device_flows: std::sync::Mutex::default(),
        default_profile_id,
        mcp_service: super::state::McpService::spawn(mcp_manager),
        permission_approver,
        workspace_approver,
        ask_user_approver,
        tool_dispatchers,
        fetched_models_cache: super::state::RefreshableCache::new(Duration::from_secs(20)),
        config: config.clone(),
        live_limits,
        ui_event_bus: ui_event_bus.clone(),
        container_prepare,
        container_manager,
        pending_transcripts: super::disk_exhaustion::PendingTranscriptStore::default(),
        browser_manager: arc_swap::ArcSwapOption::from(browser_manager),
        browser_owner_session_id: arc_swap::ArcSwapOption::empty(),
        browser_lifecycle_tx,
        bot_service: bot_service.clone(),
        bot_events_tx,
        computer: Arc::new(crate::computer::ComputerAgent::new(may_dir.clone(), config)),
        remote_access_manager,
        tcp_listeners: super::TcpListeners::new(),
        cloud_sessions,
        cloud_home_bridge,
        swarm_mirrors: super::swarm_peers::SwarmMirrorState::default(),
        buffered_cloud_notices: super::swarm_peers::BufferedCloudNotices::new(
            db_for_archive.clone(),
        ),
        pushed_providers,
        sleep: sleep_state,
        notification_service: notification_service.clone(),
        memory_processor,
        local_url_port_mapper: Arc::new(super::local_url_mapper::LocalUrlPortMapper::new()),
        title_generation_queue,
        location_provider: crate::location::LocationProvider::new(),
        runtime_service,
        session_prompts,
        task_runtime: task_runtime.clone(),
        tool_distribution,
        tool_environments,
        job_server,
        services,
        quota_patterns: crate::quota::QuotaPatterns::default(),
        vision_ocr: crate::vision_ocr::VisionOcr::new(),
        secret_patterns: crate::secrets::SecretPatterns::default(),
        may_dir,
        search_index_wake_tx,
        search_index_wake,
        search_index_status: crate::repo_search::indexer::IndexerStatus::default(),
        daemon_shutdown: Arc::new(tokio::sync::Notify::new()),
        draining: std::sync::atomic::AtomicBool::new(false),
        build_id: crate::current_build_id().context("failed to identify the running build")?,
        turn_hub: Arc::new(super::chat::TurnHub::default()),
        parked_agents: super::chat::ParkedAgents::default(),
        session_prewarms: super::chat::SessionPrewarms::default(),
        repo_gate_locks: std::sync::Mutex::default(),
        repo_gate_stamps: std::sync::Mutex::default(),
        agent_forks: crate::agent_link::ForkHosts::default(),
        aux_tasks: super::chat::AuxTasks::default(),
        recap_schedules: super::chat::RecapSchedules::default(),
        session_background: super::chat::SessionBackgrounds::default(),
        pr_checks: super::pr_checks::PrChecksCache::default(),
        tunnels: Arc::new(super::tunnel::TunnelRegistry::new()),
        connectivity,
        session_events_epoch: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| {
                u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
            }),
        session_change_tx,
        session_change_rx,
        session_publisher_once: std::sync::Once::new(),
    });

    state.ensure_session_publisher();
    if let Some(browser_manager) = state.browser_manager() {
        state.attach_browser_idle_hooks(&browser_manager);
    }
    bot_session_bridge.bind(state.clone());
    state
        .bot_service
        .set_messaging(super::chat::agent_messaging(&state));
    if let Err(error) = state.bot_service.start_all().await {
        tracing::warn!(%error, "failed to start persisted May Bots");
    }
    let _bot_scheduler = state.bot_service.spawn_scheduler();
    let swarm = crate::swarm::SwarmService::new(
        super::chat::agent_messaging(&state),
        state.may_dir.clone(),
        state.config.clone(),
    )
    .with_transport(super::swarm_peers::DaemonSwarmTransport::new(state.clone()));
    state.services.set_swarm(swarm.clone());
    state
        .services
        .set_fusion(super::daemon_fusion::DaemonSidekickExecutor::service(
            state.clone(),
        ));
    state
        .services
        .set_truman(super::daemon_truman::DaemonTrumanExecutor::service(
            state.clone(),
        ));
    if let Err(error) = swarm.reconcile().await {
        tracing::warn!(%error, "failed initial swarm board reconciliation");
    }
    spawn_swarm_reconciler(&state, swarm);

    super::chat::restart_interrupted_sessions(&state)
        .await
        .context("failed to restart the sessions an unexpected exit interrupted")?;
    super::chat::resume_pending_follow_up_runs(state.clone())
        .await
        .context("failed to resume persisted pending session runs")?;

    // Spawn background tasks
    {
        let may_dir = state.may_dir.clone();
        let tool_distribution = state.tool_distribution.clone();
        let tool_environments = state.tool_environments.clone();
        let edit_mode = state.config_snapshot().experimental.edit_mode;
        state.tokio_handle.spawn(async move {
            crate::agent::prewarm_host_tools(
                &may_dir,
                &tool_distribution,
                &tool_environments,
                edit_mode,
            )
            .await;
        });
    }
    // Build the shared HTTP transport — TLS engine and the platform trust
    // store — at daemon startup, off the async worker, so the first session's
    // LLM request never pays the one-time verifier construction.
    state
        .tokio_handle
        .spawn(blocking::unblock(|| drop(zenwave::client())));
    // Pre-warm the provider model list (so custom models never wait for
    // `/v1/models` on the first turn) and profile geolocation when enabled.
    {
        let warm_state = state.clone();
        state.tokio_handle.spawn(async move {
            let config = (*warm_state.config_snapshot()).clone();
            let _ = warm_state
                .fetched_models_cache
                .get_or_refresh(move || async move { fetch_all_models(&config).await })
                .await;
        });
    }
    {
        let warm_state = state.clone();
        state.tokio_handle.spawn(async move {
            if let Ok(profiles) = warm_state.db().list_profiles().await
                && profiles.iter().any(|profile| profile.location_aware)
            {
                let _ = warm_state.location_provider.get().await;
            }
        });
    }
    super::archive::spawn(state.clone());
    {
        let warm_state = state.clone();
        state.tokio_handle.spawn(async move {
            if warm_state.container_manager.load_full().is_some() {
                return;
            }
            match crate::container::ContainerRuntime::detect().await {
                Ok(runtime) => {
                    tracing::info!(kind = %runtime.kind, "Container runtime detected");
                    let manager = Arc::new(
                        crate::container::lifecycle::ContainerManager::new(
                            Arc::new(runtime),
                            warm_state.may_dir.clone(),
                        )
                        .with_live_config(warm_state.config.clone()),
                    );
                    if warm_state.container_manager.load_full().is_none() {
                        let _auto_stop = manager.spawn_auto_stop_task();
                        warm_state.container_manager.store(Some(manager));
                    }
                }
                Err(error) => {
                    tracing::debug!("No container runtime available: {error}");
                }
            }
        });
    }
    super::disk_exhaustion::spawn_pending_transcript_flusher(&state);
    super::chat::spawn_shared_tool_dispatchers(state.clone(), tool_queues);
    super::title_generation::spawn_worker(state.clone(), title_generation_rx);
    super::user_wait::spawn_notifier(&state);
    super::chat::spawn_background_watcher(state.clone(), state.ui_event_bus.clone());
    super::chat::spawn_task_wake_dispatcher(state.clone(), task_wake_rx);
    let scheduler = crate::scheduler::TaskScheduler::new(task_runtime);
    let _scheduler = scheduler.spawn();
    super::artifacts::spawn_artifact_watcher(&state);
    super::daemon_config::spawn_config_file_watcher(&state);
    super::pr_checks::spawn(state.clone());
    super::auto_update::spawn(state.clone());
    // The tailscale-serve listener trusts Serve's identity header; a direct
    // non-loopback bind trusts only the peer's `WhoIs`-resolved login. On a
    // cloud home it also admits the fronting daemon's bearer token.
    super::peers::DaemonPeerFabric::install_cloud_bridge(&state);
    let mut remote_sources: Vec<Box<dyn super::auth::IdentitySource>> =
        vec![Box::new(state.remote_access_manager.tailscale_identity())];
    if let Some(home) = &cloud_home {
        remote_sources.push(Box::new(super::auth::FrontingTokenIdentitySource::new(
            home.digest().context("the cloud home record is unusable")?,
            home.owner.clone(),
        )));
    }
    let remote_router = build_router(
        state.clone(),
        mode,
        super::auth::RequireIdentity::new(remote_sources),
    );
    let node_names =
        super::auth::NodeNamesCache::new(super::remote_access::TailscaleNodeNames(state.clone()));
    let whois_cache =
        super::auth::WhoisCache::new(super::remote_access::TailscalePeerWhois(state.clone()));
    let direct_router = build_router(
        state.clone(),
        mode,
        super::auth::DirectListener::with_whois(
            node_names,
            whois_cache,
            super::auth::RequireIdentity::new(vec![Box::new(
                state
                    .remote_access_manager
                    .tailscale_identity()
                    .whois_source(),
            )]),
        ),
    );
    let socket_router = build_router(state.clone(), mode, super::auth::SocketOwner);
    let loopback_router = build_router(state.clone(), mode, super::auth::LoopbackOnly);
    let webhook_router = build_webhook_router(state.clone());
    Ok(StartedDaemon {
        state,
        socket_router,
        loopback_router,
        remote_router,
        direct_router,
        cloud_home,
        webhook_router,
    })
}

fn api_routes() -> Route {
    use super::artifacts::{
        get_artifact_preview, get_artifact_runtime_bridge, get_artifact_runtime_preview,
        get_output_preview, get_session_runtime, get_slidev_static_asset, list_session_artifacts,
        map_container_local_url, prepare_slidev_preview, report_artifact_diagnostics,
    };
    use super::bootstrap::get_bootstrap;
    use super::bots::{
        create_bot, delete_bot, delete_bot_schedule, get_bot, get_bot_memory,
        get_bot_memory_history, list_bot_approvals, list_bot_delegates, list_bot_inbox,
        list_bot_messages, list_bot_schedules, list_bot_trace, list_bots, post_bot_message,
        resolve_bot_approval, stop_bot_delegate, update_bot,
    };
    use super::browser::{
        browser_offer, browser_resize_viewport, browser_start, browser_status, browser_stop,
        browser_takeover_start, browser_takeover_stop,
    };

    use super::daemon_config::{
        add_mcp_server, add_ssh_server, copilot_logout, copilot_start, copilot_status,
        copilot_stream, delete_skill, get_memory, get_ui_config, install_skill, list_mcp_servers,
        list_skills, reconnect_mcp_server, remove_mcp_server, remove_ssh_server, save_full_config,
        save_memory, set_job_pool, set_last_model, set_truman_effort, set_truman_model,
        set_update_channel,
    };
    use super::daemon_sleep::{end_sleep, get_sleep, start_sleep};
    use super::events::stream_events;
    use super::forge_auth::{
        configure_forge_auth, forge_logout, forge_oauth_poll, forge_oauth_start, list_forge_auth,
    };
    use super::notifications::{
        get_vapid_key, list_network_access_logs, list_notification_mailbox, subscribe,
        test_notification, unsubscribe,
    };
    use super::profiles::{
        create_folder, create_profile, delete_folder, delete_profile, get_profile_remote_servers,
        get_profile_sessions, list_profiles, remove_profile_codespaces, set_profile_codespaces,
        set_profile_remote_servers, update_folder, update_profile,
    };
    use super::prs::{close_pr, list_prs, merge_pr};
    use super::remote_access::{get_remote_access_status, start_remote_access, stop_remote_access};
    use super::sessions::{
        append_session_history, create_session, delete_all_sessions, delete_session, get_session,
        get_session_context_debug, get_session_prs, get_session_queue, get_session_tasks,
        list_sessions, lookup_issues, patch_session, remove_queue_entry, save_session_tasks,
    };
    use super::tasks::{
        approve_task, create_task, delete_task, get_task, invoke_webhook_task, list_tasks,
        run_task, update_task,
    };

    Route::new((
        Route::new((
            "/health".at(health),
            "/daemon".route(Route::new((
                "/shutdown".post(shutdown_daemon),
                "/local-listener".put(ensure_local_listener),
            ))),
            "/artifact-runtime.js".at(get_artifact_runtime_bridge),
            "/bootstrap".at(get_bootstrap),
            "/models".route(Route::new((
                "".at(models),
                "/by-provider".at(models_by_provider),
            ))),
            "/github/repos".at(super::github_repos::list_github_repos),
            "/forge-auth".route(Route::new((
                "".at(list_forge_auth),
                "/configure".post(configure_forge_auth),
                "/logout".post(forge_logout),
                "/oauth/start".post(forge_oauth_start),
                "/oauth/poll".post(forge_oauth_poll),
            ))),
            "/events".at(stream_events),
            "/logs".route(Route::new(("/requests".at(get_request_logs),))),
            "/prs".route(Route::new((
                "".at(list_prs),
                "/{id}/merge".post(merge_pr),
                "/{id}/close".post(close_pr),
            ))),
            "/session-names".post(super::sessions::issue_session_name),
            "/cloud-home".route(Route::new((
                "/providers/{id}".put(super::cloud_home::push_provider),
                "/tiers".put(super::cloud_home::push_tiers),
                "/peer-rpc".at(super::cloud_home::poll_peer_rpc),
                "/peer-rpc/{id}".post(super::cloud_home::reply_peer_rpc),
            ))),
            "/peers".route(Route::new((
                "/agents".at(super::peers::get_peer_agents),
                "/agents/{id}/messages".post(super::peers::post_peer_message),
                "/agents/{id}/btw".post(super::peers::post_peer_btw),
                "/swarm/state".at(super::swarm_peers::get_peer_swarm_state),
                "/swarm/read".post(super::swarm_peers::post_peer_swarm_read),
                "/swarm/post".post(super::swarm_peers::post_peer_swarm_post),
                "/swarm/pr".post(super::swarm_peers::post_peer_swarm_pr),
                "/swarm/deliver".post(super::swarm_peers::post_peer_swarm_deliver),
            ))),
            "/sessions".route(Route::new((
                "".at(list_sessions),
                "".post(create_session),
                "/delete-all".post(delete_all_sessions),
                "/{id}".route(Route::new((
                    Route::new((
                        "".at(get_session),
                        "".patch(patch_session),
                        "".delete(delete_session),
                        "/events".at(super::session_events::stream_session_events),
                        "/history".post(append_session_history),
                        "/attachments".post(super::attachments::post_attachment),
                        "/files/{*path}".at(super::attachments::get_session_file),
                        "/transcript".at(super::transcript::get_transcript),
                        "/queue".at(get_session_queue),
                        "/queue/{entryId}".delete(remove_queue_entry),
                        "/turns".post(super::chat::post_turn),
                        "/turns/current".delete(super::chat::delete_current_turn),
                        "/actions/{name}".post(super::chat::post_session_action),
                        "/issues/lookup".post(lookup_issues),
                    )),
                    Route::new((
                        "/tasks".at(get_session_tasks),
                        "/prs".at(get_session_prs),
                        "/repo-clones".at(super::sessions::get_session_repo_clones),
                        "/tasks".put(save_session_tasks),
                        "/runtime".at(get_session_runtime),
                        "/context-debug".at(get_session_context_debug),
                        "/artifacts".at(list_session_artifacts),
                        "/artifacts/preview".at(get_artifact_preview),
                        "/artifacts/slidev/preview".at(prepare_slidev_preview),
                        "/artifacts/slidev-static/{buildKey}/{*path}".at(get_slidev_static_asset),
                        "/outputs/preview".at(get_output_preview),
                        "/artifacts/local-url-map".post(map_container_local_url),
                    )),
                    Route::new(("/computer".route(Route::new((
                        "/status".at(super::daemon_computer::computer_status),
                        "/start".post(super::daemon_computer::computer_start),
                        "/stop".post(super::daemon_computer::computer_stop),
                        "/offer".post(super::daemon_computer::computer_offer),
                        "/takeover/start".post(super::daemon_computer::computer_takeover_start),
                        "/takeover/stop".post(super::daemon_computer::computer_takeover_stop),
                    ))),)),
                    Route::new((
                        "/context-report".at(super::chat::context_report),
                        "/usage".at(super::chat::usage_report),
                    )),
                    Route::new((
                        "/background".at(super::chat::get_background),
                        "/issues".at(super::session_events::get_session_issues),
                        "/jobs/read".at(super::chat::read_job),
                        "/jobs/{pid}".at(super::chat::get_job),
                        "/jobs/{pid}/kill".post(super::chat::kill_job),
                        "/subagents".delete(super::chat::cancel_subagents),
                        "/subagents/{runId}".delete(super::chat::cancel_subagent),
                    )),
                    Route::new((
                        "/artifacts/runtime/preview".at(get_artifact_runtime_preview),
                        "/artifacts/diagnostics".post(report_artifact_diagnostics),
                    )),
                    Route::new((
                        "/ids".post(super::session_ids::lease_session_id),
                        "/ids/{word}".delete(super::session_ids::release_session_id),
                        "/ids/{word}/keep".post(super::session_ids::keep_session_id),
                        "/stored-ids/{word}".delete(super::session_ids::release_stored_session_id),
                    )),
                ))),
            ))),
            "/profiles".route(Route::new((
                "".at(list_profiles),
                "".post(create_profile),
                "/{id}".put(update_profile),
                "/{id}".delete(delete_profile),
                "/{id}/sessions".at(get_profile_sessions),
                "/{id}/folders".post(create_folder),
                "/{id}/remotes".at(get_profile_remote_servers),
                "/{id}/remotes".put(set_profile_remote_servers),
                "/{id}/cloud/codespaces".put(set_profile_codespaces),
                "/{id}/cloud/codespaces/catalog".post(super::sessions::cloud_catalog),
                "/{id}/cloud/codespaces".delete(remove_profile_codespaces),
            ))),
        )),
        Route::new((
            "/folders".route(Route::new((
                "/{id}".put(update_folder),
                "/{id}".delete(delete_folder),
            ))),
            "/interactions".route(Route::new((
                "/{id}".post(super::interaction::respond_interaction),
            ))),
            "/config".route(Route::new((
                "".at(get_ui_config),
                "/full".post(save_full_config),
                "/last-model".post(set_last_model),
                "/truman-model".post(set_truman_model),
                "/truman-effort".post(set_truman_effort),
                "/job-pool".put(set_job_pool),
                "/update-channel".put(set_update_channel),
            ))),
        )),
        Route::new((
            "/memory".route(Route::new(("".at(get_memory), "".post(save_memory)))),
            "/ssh".route(Route::new((
                "".post(add_ssh_server),
                "/{name}".delete(remove_ssh_server),
            ))),
            "/acp-agents".route(Route::new((
                "".at(super::acp_agents::list_acp_agents),
                "".post(super::acp_agents::connect_acp_agent),
                "/{name}".delete(super::acp_agents::disconnect_acp_agent),
            ))),
            "/mcp".route(Route::new((
                "".at(list_mcp_servers),
                "".post(add_mcp_server),
                "/{name}".delete(remove_mcp_server),
                "/{name}/reconnect".post(reconnect_mcp_server),
            ))),
            "/skills".route(Route::new((
                "".at(list_skills),
                "/install".post(install_skill),
                "/{dir}".delete(delete_skill),
            ))),
            "/rules/import".post(super::daemon_rules_import::import_rules),
            "/tasks".route(Route::new((
                "".at(list_tasks),
                "".post(create_task),
                "/webhook/{token}".post(invoke_webhook_task),
                "/{id}".at(get_task),
                "/{id}".put(update_task),
                "/{id}".delete(delete_task),
                "/{id}/approve".post(approve_task),
                "/{id}/run".post(run_task),
            ))),
            "/copilot".route(Route::new((
                "/status".at(copilot_status),
                "/start".post(copilot_start),
                "/stream".at(copilot_stream),
                "/logout".post(copilot_logout),
            ))),
            "/tunnels".route(Route::new((
                "".post(super::tunnel::register_tunnel),
                "/{session}/{id}".at(super::tunnel::get_tunnel),
            ))),
            "/browser".route(Route::new((
                "/status".at(browser_status),
                "/start".post(browser_start),
                "/stop".post(browser_stop),
                "/offer".post(browser_offer),
                "/viewport".post(browser_resize_viewport),
                "/takeover/start".post(browser_takeover_start),
                "/takeover/stop".post(browser_takeover_stop),
            ))),
            "/sleep".route(Route::new((
                "".at(get_sleep),
                "".post(start_sleep),
                "".delete(end_sleep),
            ))),
            "/remote-access".route(Route::new((
                "/status".at(get_remote_access_status),
                "/start".post(start_remote_access),
                "/stop".post(stop_remote_access),
            ))),
            "/push".route(Route::new((
                "/vapid-key".at(get_vapid_key),
                "/subscribe".post(subscribe),
                "/unsubscribe".post(unsubscribe),
                "/test".post(test_notification),
            ))),
            "/notifications".route(Route::new((
                "/mailbox".at(list_notification_mailbox),
                "/network-access".at(list_network_access_logs),
            ))),
            "/bots".route(Route::new((
                "".at(list_bots),
                "".post(create_bot),
                "/{id}".route(Route::new((
                    "".at(get_bot),
                    "".patch(update_bot),
                    "".delete(delete_bot),
                    "/messages".at(list_bot_messages),
                    "/messages".post(post_bot_message),
                    "/trace".at(list_bot_trace),
                    "/inbox".at(list_bot_inbox),
                    "/delegates".at(list_bot_delegates),
                    "/delegates/{agentId}/stop".post(stop_bot_delegate),
                    "/approvals".at(list_bot_approvals),
                    "/approvals/{requestId}".post(resolve_bot_approval),
                    "/schedules".at(list_bot_schedules),
                    "/schedules/{scheduleId}".delete(delete_bot_schedule),
                    "/memory".at(get_bot_memory),
                    "/memory/history".at(get_bot_memory_history),
                ))),
            ))),
        )),
    ))
}

fn tunnel_routes() -> Route {
    Route::new((
        "/tunnel/{session}/{id}".any(super::tunnel::tunnel_proxy),
        "/tunnel/{session}/{id}/".any(super::tunnel::tunnel_proxy),
        "/tunnel/{session}/{id}/{*path}".any(super::tunnel::tunnel_proxy),
    ))
}

/// User-facing artifact pages: `/profile/{profileId}/session/{sessionId}/artifacts`
/// browses a session's artifact directory with rendered previews for
/// browsers and raw bytes for everything else.
fn artifact_page_routes() -> Route {
    use super::artifact_pages::serve_artifact;
    Route::new((
        "/{profileId}/session/{sessionId}/artifacts".at(serve_artifact),
        "/{profileId}/session/{sessionId}/artifacts/{*path}".at(serve_artifact),
    ))
}

/// The router of the public Funnel listener: the webhook delivery route and
/// nothing else, so no other route is reachable through it. Authentication
/// is the delivery's own token and signature.
pub fn build_webhook_router(state: Arc<DaemonState>) -> Router {
    use super::tasks::invoke_webhook_task;
    let api = "/api".route(Route::new((
        "/tasks".route(Route::new(("/webhook/{token}".post(invoke_webhook_task),))),
    )));
    Route::new((api,)).middleware(State(state)).build()
}

/// The daemon's routes behind `policy`, the listener's access policy (see
/// [`super::auth`]). It is the outermost layer, so it decides before any
/// route, 404 or the tunnel `Referer` fallback runs.
pub fn build_router(
    state: Arc<DaemonState>,
    mode: DaemonMode,
    policy: impl skyzen::middleware::Middleware,
) -> Router {
    let api = "/api"
        .route(api_routes())
        .with(CompressionMiddleware::new());
    let tunnel = tunnel_routes();
    let artifact_pages = "/profile".route(artifact_page_routes());
    let fallback = super::tunnel::TunnelRefererFallback::new(state.clone());

    // Layers run outermost-first in registration order: the access policy,
    // then the relay of cloud sessions to their codespace daemons.
    let relay = super::cloud_sessions::CloudSessionRelay::new(state.cloud_sessions.clone());
    match mode {
        DaemonMode::Rest => Route::new((api, tunnel, artifact_pages))
            .layer(policy)
            .layer(relay)
            .layer(fallback)
            .middleware(State(state))
            .build(),
        DaemonMode::Ui => {
            #[cfg(feature = "ui")]
            {
                Route::new((
                    api,
                    tunnel,
                    artifact_pages,
                    EmbeddedStaticDir::new("/", &WEB_UI_DIST).spa(),
                ))
                .layer(policy)
                .layer(relay)
                .layer(fallback)
                .middleware(State(state))
                .build()
            }
            #[cfg(not(feature = "ui"))]
            {
                let _ = (api, relay);
                panic!(
                    "`may gui` should fail before router construction when the `ui` feature is disabled"
                );
            }
        }
    }
}

// ── System / Meta handlers ────────────────────────────────

async fn health(
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<super::types::DaemonHealth>> {
    Ok(Json(super::types::DaemonHealth {
        ok: true,
        pid: std::process::id(),
        build: state.build_id.clone(),
        search_index: state.search_index_status.snapshot(),
        local_listener: state
            .remote_access_manager
            .local_listener_addr()
            .map(|addr| addr.to_string()),
    }))
}

async fn shutdown_daemon(State(state): State<Arc<DaemonState>>) -> SkyResult<Json<ApiHealth>> {
    state
        .draining
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // Wake every shutdown waiter — the drain task and the background loops —
    // not just one; the `draining` flag latches shutdown for waiters that
    // have not registered yet.
    state.daemon_shutdown.notify_waiters();
    Ok(Json(super::types::API_OK))
}

/// `PUT /api/daemon/local-listener`: binds the loopback listener the web UI
/// is served on (`rest`/`gui`), pinning its port into `[daemon] port`.
async fn ensure_local_listener(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<super::types::LocalListenerRequest>,
) -> SkyResult<Json<super::types::LocalListenerResponse>> {
    let addr = state
        .tcp_listeners
        .ensure_local(req.port, &state)
        .await
        .map_err(|error| super::error::bad_request_error(error.to_string()))?;
    state
        .save_and_update_config(|config| config.daemon.port = Some(addr.port()))
        .await
        .map_err(internal_error)?;
    state.notify_ui_events(crate::ui_event_bus::UiEventTopics::CONFIG);
    Ok(Json(super::types::LocalListenerResponse {
        port: addr.port(),
    }))
}

async fn get_request_logs(
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<RequestLogsResponse>> {
    let logs = state
        .db()
        .list_request_logs(300)
        .await
        .map_err(internal_error)?
        .into_iter()
        .map(RequestLogEntry::from)
        .collect::<Vec<_>>();
    let cache_summary = state
        .db()
        .assistant_cache_usage_summary()
        .await
        .map(RequestLogCacheSummary::from)
        .map_err(internal_error)?;
    Ok(Json(RequestLogsResponse {
        logs,
        cache_summary,
    }))
}

async fn models(State(state): State<Arc<DaemonState>>) -> SkyResult<Json<ModelsResponse>> {
    let tokio_handle = state.tokio_handle.clone();
    let result = tokio_handle
        .spawn(async move {
            let config = (*state.config_snapshot()).clone();
            let refresh_config = config.clone();
            let fetched = state
                .fetched_models_cache
                .get_or_refresh(move || async move { fetch_all_models(&refresh_config).await })
                .await;
            build_models_response(&config, fetched, true)
        })
        .await;
    let result = result.map_err(internal_error)?;
    Ok(Json(result))
}

/// The effort levels the web composer offers for a model: the shared ladder,
/// or none when the catalog serves no effort rungs for the family and the
/// model does not report reasoning.
fn model_effort_ladder(
    config: &MayConfig,
    family_rungs: &crate::models::FamilyEffortRungs,
    provider_id: &str,
    model_id: &str,
    abilities: &[String],
) -> Vec<String> {
    let family = crate::models::effort_family_base(model_id);
    let served = family_rungs.contains_key(&(provider_id.to_string(), family.clone()));
    let reasons = abilities.iter().any(|ability| ability == "reasoning")
        || lookup_model_info(model_id)
            .or_else(|| lookup_model_info(&family))
            .is_some_and(|info| {
                info.abilities()
                    .contains(&aither_core::llm::model::Ability::Reasoning)
            });
    if !served && !reasons {
        return Vec::new();
    }
    let provider_type = config
        .provider
        .get(provider_id)
        .map(|instance| instance.resolve_type(provider_id));
    crate::models::effort_ladder(family_rungs, provider_id, model_id, provider_type)
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn build_models_response(
    config: &MayConfig,
    fetched: Vec<crate::models::FetchedModel>,
    include_static_metadata: bool,
) -> ModelsResponse {
    let mut model_map = std::collections::HashMap::<String, ModelInfoItem>::new();
    let mut family_rungs = crate::models::FamilyEffortRungs::new();
    crate::models::record_family_effort_rungs(&mut family_rungs, &fetched);
    let registry = aither_models::ModelRegistry::bundled();
    let outdated_index = crate::models::OutdatedIndex::of(registry);

    for item in fetched {
        let selector = crate::ModelSelector::new(&item.provider_id, &item.id).to_string();
        let new_entry = ModelInfoItem {
            id: selector.clone(),
            model_id: item.id.clone(),
            provider_id: item.provider_id.clone(),
            nickname: item.nickname,
            context_window: item.context_window,
            effort_ladder: model_effort_ladder(
                config,
                &family_rungs,
                &item.provider_id,
                &item.id,
                &item.abilities,
            ),
            abilities: item.abilities,
            outdated: item.outdated,
        };
        model_map
            .entry(selector)
            .and_modify(|existing| {
                // Prefer the entry with more abilities (richer metadata).
                if new_entry.abilities.len() > existing.abilities.len() {
                    *existing = new_entry.clone();
                }
            })
            .or_insert(new_entry);
    }

    for tier in crate::config::ModelTier::ALL {
        for selector in config.models.models_for_tier(*tier) {
            let selector_key = selector.to_string();
            model_map.entry(selector_key.clone()).or_insert_with(|| {
                let static_info = if include_static_metadata {
                    lookup_model_info(selector.model_id())
                } else {
                    None
                };
                let (nickname, context_window, abilities) = static_info.map_or_else(
                    || (selector.model_id().to_string(), None, Vec::new()),
                    |info| {
                        (
                            info.display_name().unwrap_or_else(|| info.id()).to_string(),
                            info.max_input_tokens(),
                            info.abilities()
                                .iter()
                                .map(|a| a.label().to_string())
                                .collect::<Vec<_>>(),
                        )
                    },
                );
                ModelInfoItem {
                    id: selector_key,
                    model_id: selector.model_id().to_string(),
                    provider_id: selector.provider_id().to_string(),
                    nickname,
                    context_window,
                    effort_ladder: model_effort_ladder(
                        config,
                        &family_rungs,
                        selector.provider_id(),
                        selector.model_id(),
                        &abilities,
                    ),
                    abilities,
                    outdated: outdated_index.is_outdated_id(registry, selector.model_id()),
                }
            });
        }
    }

    // Canonicalize nicknames: prefer aither_models as the single source of truth for
    // display names. This eliminates placeholder names from providers (e.g. Copilot
    // returning "OpenAI model" or "github") without needing a hardcoded blocklist.
    if include_static_metadata {
        for item in model_map.values_mut() {
            if let Some(info) = lookup_model_info(&item.model_id) {
                item.nickname = info.display_name().unwrap_or_else(|| info.id()).to_string();
            }
        }
    }

    let mut details = model_map.into_values().collect::<Vec<_>>();
    details.sort_by(|a, b| {
        a.provider_id
            .cmp(&b.provider_id)
            .then(a.model_id.cmp(&b.model_id))
    });
    let models_list = details.iter().map(|d| d.id.clone()).collect::<Vec<_>>();
    ModelsResponse {
        models: models_list,
        details,
    }
}

async fn models_by_provider(
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<ProviderModelsResponse>> {
    let tokio_handle = state.tokio_handle.clone();
    let result = tokio_handle
        .spawn(async move {
            let config = (*state.config_snapshot()).clone();
            let refresh_config = config.clone();
            let fetched = state
                .fetched_models_cache
                .get_or_refresh(move || async move { fetch_all_models(&refresh_config).await })
                .await;
            build_provider_models_response(&config, fetched)
        })
        .await;
    let result = result.map_err(internal_error)?;
    Ok(Json(result))
}

fn build_provider_models_response(
    config: &MayConfig,
    fetched: Vec<crate::models::FetchedModel>,
) -> ProviderModelsResponse {
    let mut grouped: std::collections::HashMap<String, Vec<ModelInfoItem>> =
        std::collections::HashMap::new();
    let mut family_rungs = crate::models::FamilyEffortRungs::new();
    crate::models::record_family_effort_rungs(&mut family_rungs, &fetched);

    for item in fetched {
        let selector = crate::ModelSelector::new(&item.provider_id, &item.id).to_string();
        let effort_ladder = model_effort_ladder(
            config,
            &family_rungs,
            &item.provider_id,
            &item.id,
            &item.abilities,
        );
        grouped
            .entry(item.provider_id.clone())
            .or_default()
            .push(ModelInfoItem {
                id: selector,
                model_id: item.id,
                provider_id: item.provider_id,
                nickname: item.nickname,
                context_window: item.context_window,
                effort_ladder,
                abilities: item.abilities,
                outdated: item.outdated,
            });
    }

    let mut providers = grouped
        .into_iter()
        .map(|(provider_id, mut details)| {
            details.sort_by(|a, b| a.model_id.cmp(&b.model_id));
            details.dedup_by(|a, b| a.id == b.id);
            let models_list = details.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
            ProviderModelsItem {
                provider_id,
                models: models_list,
                details,
            }
        })
        .collect::<Vec<_>>();

    providers.sort_by(|a, b| a.provider_id.cmp(&b.provider_id));
    ProviderModelsResponse { providers }
}

/// Settles what a daemon that exited left running: session runtimes and
/// scheduled-task runs. The two touch separate tables, so they run together.
async fn recover_persisted_runs_after_restart(
    runtime_service: &crate::session::SessionRuntimeService,
    db: &crate::db::ChatDb,
    previous: crate::db::PreviousDaemon,
) -> anyhow::Result<()> {
    let ((sessions, task_runs), cards) = futures_lite::future::zip(
        futures_lite::future::zip(
            runtime_service.runs().recover_after_restart(previous),
            db.recover_task_runs_after_restart(),
        ),
        db.interrupt_running_subagent_cards(),
    )
    .await;
    sessions.context("failed to reconcile persisted session runtime state after restart")?;
    task_runs.context("failed to reconcile persisted scheduled-task runs after restart")?;
    cards.context("failed to settle the subagent cards a stopped daemon left running")?;
    Ok(())
}

fn spawn_swarm_reconciler(state: &DaemonState, swarm: crate::swarm::SwarmService) {
    use crate::ui_event_bus::UiEventTopics;
    let mut rx = state.ui_event_bus.subscribe();
    let shutdown = state.daemon_shutdown.clone();
    tokio::spawn(async move {
        let relevant = UiEventTopics::PROFILE_SESSIONS
            | UiEventTopics::SESSION_RUNTIMES
            | UiEventTopics::REMOTE_ACCESS
            | UiEventTopics::CLOUD_SESSION
            | UiEventTopics::CONFIG;
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let _ = tick.tick().await;
        loop {
            tokio::select! {
                () = shutdown.notified() => break,
                _ = tick.tick() => {
                    if swarm.is_enabled()
                        && let Err(error) = swarm.reconcile().await
                    {
                        tracing::warn!(%error, "periodic swarm reconciliation failed");
                    }
                }
                received = rx.recv() => match received {
                    Ok(topics) if topics.intersects(relevant) => {
                        if let Err(error) = swarm.reconcile().await {
                            tracing::warn!(%error, "swarm reconciliation failed");
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if let Err(error) = swarm.reconcile().await {
                            tracing::warn!(%error, "swarm reconciliation after lag failed");
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    #[cfg(not(feature = "ui"))]
    use super::DaemonMode;
    use super::{
        build_models_response, build_provider_models_response, recover_persisted_runs_after_restart,
    };
    use crate::config::MayConfig;
    use crate::models::FetchedModel;

    fn fetched(id: &str, abilities: &[&str]) -> FetchedModel {
        FetchedModel {
            id: id.to_string(),
            nickname: id.to_string(),
            context_window: None,
            abilities: abilities.iter().map(ToString::to_string).collect(),
            provider_id: "relay".to_string(),
            outdated: false,
        }
    }

    #[tokio::test]
    async fn startup_recovery_interrupts_running_task_runs() {
        use crate::db::{ChatDb, CreateScheduledTaskParams};
        use crate::session::SessionRuntimeService;
        use crate::task_trigger::PersistedTaskTrigger;
        use crate::ui_event_bus::UiEventBus;

        let dir = tempfile::tempdir().expect("temp dir");
        let db = ChatDb::open(&dir.path().join("history.db"))
            .await
            .expect("db opens");
        db.create_scheduled_task(CreateScheduledTaskParams {
            id: "task-1",
            profile_id: "profile-1",
            session_id: Some("session-1"),
            name: "Demo task",
            trigger: &PersistedTaskTrigger::Event {
                event_name: "chat.turn.completed".to_string(),
            },
            cron_expression: None,
            run_at: None,
            script_path: None,
            script_inline: Some("echo hi"),
            needs_network: false,
            timeout_secs: 60,
        })
        .await
        .expect("task persists");
        let task = db
            .get_scheduled_task("task-1")
            .await
            .expect("task lookup")
            .expect("task exists");
        db.start_task_run("run-1", &task, "event")
            .await
            .expect("run persists");
        let running = crate::command_reading::Card::Subagent {
            agent: "explorer".to_string(),
            title: "Map".to_string(),
            state: crate::command_reading::SubagentState::Running,
            started_at: jiff::Timestamp::UNIX_EPOCH,
            finished_at: None,
            result: None,
        };
        db.set_tool_card("session-1", "call-1", &running)
            .await
            .expect("card persists");
        assert_eq!(
            db.task_run_status("run-1")
                .await
                .expect("status")
                .as_deref(),
            Some("running")
        );

        let service = SessionRuntimeService::new(
            db.clone(),
            UiEventBus::new(),
            crate::session::MayHomePaths::new(dir.path().join("home")),
        );
        recover_persisted_runs_after_restart(&service, &db, crate::db::PreviousDaemon::Stopped)
            .await
            .expect("startup recovery succeeds");

        assert_eq!(
            db.task_run_status("run-1")
                .await
                .expect("status")
                .as_deref(),
            Some("interrupted")
        );
        let cards = db.tool_cards("session-1").await.expect("cards");
        assert_eq!(cards["call-1"], running.interrupted());
        assert!(matches!(
            cards["call-1"],
            crate::command_reading::Card::Subagent {
                state: crate::command_reading::SubagentState::Interrupted,
                ..
            }
        ));
    }

    #[test]
    fn model_lists_carry_each_models_effort_ladder() {
        let models = vec![
            fetched("o4-mini-low", &[]),
            fetched("o4-mini-high", &[]),
            fetched("gpt-reasoner", &["reasoning"]),
            fetched("plain-chat", &["tool_use"]),
        ];
        let config = MayConfig::default();
        let ladders = |details: &[crate::types::ModelInfoItem]| {
            details
                .iter()
                .map(|item| (item.model_id.clone(), item.effort_ladder.clone()))
                .collect::<std::collections::HashMap<_, _>>()
        };

        let flat = ladders(&build_models_response(&config, models.clone(), false).details);
        let grouped = build_provider_models_response(&config, models);
        let grouped = ladders(&grouped.providers[0].details);
        for ladders in [flat, grouped] {
            assert_eq!(ladders["o4-mini-low"], ["low", "high"]);
            assert_eq!(ladders["o4-mini-high"], ["low", "high"]);
            assert_eq!(
                ladders["gpt-reasoner"],
                ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
            );
            assert_eq!(ladders["plain-chat"].len(), 0);
        }
    }

    #[cfg(not(feature = "ui"))]
    #[test]
    fn rest_mode_is_always_supported() {
        DaemonMode::Rest
            .ensure_supported()
            .expect("rest mode should always be available");
    }

    #[cfg(not(feature = "ui"))]
    #[test]
    fn ui_mode_requires_ui_feature() {
        let error = DaemonMode::Ui
            .ensure_supported()
            .expect_err("ui mode should fail without the ui feature");
        assert_eq!(
            error.to_string(),
            "`may gui` requires the `ui` cargo feature; use `may rest` for the REST API server"
        );
    }
}
