use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::ChatDb;
use crate::SkillManager;
use crate::agent::browser_tool::BrowserToolError;
use crate::agent::browser_tool::{BrowserBroker, BrowserRequest, BrowserResult};
use crate::agent::register_tool::{RegisterBroker, RegisterRequest, RegisterResult};
use crate::agent::task_tool::TaskBroker;
use crate::ask_user::{AnswerValue, AskUserArgs, AskUserBroker, AskUserRequestPayload, Question};
use crate::browser_service::{
    BrowserServiceRequest, BrowserServiceResponse, BrowserServiceStatus,
    persist_browser_page_capture,
};
use crate::config::BrowserConfig;
use crate::network_policy::NetworkPolicyConfig;
use crate::notification::{NotificationManager, NotificationService};
use crate::scheduler::TaskRuntime;
use crate::session::{MayHomePaths, SessionStore};

/// Failures while wiring the shared IPC command brokers.
#[derive(Debug, thiserror::Error)]
pub enum ToolDispatchError {
    /// Failed to initialize notification manager.
    #[error("failed to initialize notification manager: {0}")]
    InitializeNotificationManager(crate::notification::NotificationError),
    /// Failed to load task runtime.
    #[error("failed to load task runtime: {0}")]
    LoadTaskRuntime(crate::db::ChatDbError),
    /// Failed to configure task runtime.
    #[error("failed to configure task runtime: {0}")]
    ConfigureTaskRuntime(aither_sandbox::NetworkPolicyError),
}

/// Live broker handles for the shared terminal commands.
#[derive(Debug, Clone)]
pub struct ToolDispatchers {
    /// Broker for the `task` command.
    pub task: TaskBroker,
    /// Broker for `browser` commands, when enabled.
    pub browser: Option<BrowserBroker>,
    /// Broker for skill registration.
    pub register_skills: RegisterBroker,
    /// Broker for the `tunnel` command.
    pub tunnel: crate::agent::tunnel_tool::TunnelBroker,
}

/// Dependencies needed to construct the shared IPC brokers.
#[derive(Debug, Clone)]
pub struct ToolDispatchConfig {
    /// `~/.may` data directory.
    pub may_dir: PathBuf,
    /// Working directory for spawned commands.
    pub cwd: PathBuf,
    /// Database handle.
    pub db: ChatDb,
    /// Browser automation config.
    pub browser_config: BrowserConfig,
    /// Network policy applied to brokered commands.
    pub network_policy: NetworkPolicyConfig,
    /// Broker for `ask_user` prompts.
    pub ask_user_broker: AskUserBroker,
    /// Baseline tool distribution prepared for task terminals.
    pub tool_distribution: Arc<crate::tools::ToolDistribution>,
}

#[derive(Debug, Clone)]
struct BrowserServiceRuntime {
    browser_config: BrowserConfig,
    may_dir: PathBuf,
    db: ChatDb,
}

#[derive(Debug, Clone)]
struct RegistrationRuntime {
    may_dir: PathBuf,
    cwd: PathBuf,
    db: ChatDb,
    ask_user_broker: AskUserBroker,
}

impl BrowserServiceRuntime {
    fn socket_path(&self) -> PathBuf {
        crate::session::MayHomePaths::new(self.may_dir.clone())
            .browser_dir()
            .join("runtime.sock")
    }
}

impl ToolDispatchers {
    /// Construct every broker and spawn its servicing task.
    ///
    /// # Errors
    /// Returns [`ToolDispatchError`] when a broker or its backing task fails to initialize.
    pub async fn spawn(config: ToolDispatchConfig) -> Result<Self, ToolDispatchError> {
        let ui_event_bus = crate::ui_event_bus::UiEventBus::new();
        let notification_manager = Arc::new(
            NotificationManager::new(config.may_dir.as_path(), config.db.clone())
                .await
                .map_err(ToolDispatchError::InitializeNotificationManager)?,
        );
        let notification_service = Arc::new(NotificationService::new(
            config.db.clone(),
            notification_manager,
            ui_event_bus.clone(),
        ));
        let task_runtime = Arc::new(
            TaskRuntime::load(
                config.db.clone(),
                config.may_dir.clone(),
                config.tool_distribution.clone(),
            )
            .await
            .map_err(ToolDispatchError::LoadTaskRuntime)?
            .with_notifier(notification_service.clone())
            .with_ui_event_bus(ui_event_bus)
            .with_network_policy(&config.network_policy)
            .map_err(ToolDispatchError::ConfigureTaskRuntime)?,
        );
        let registration = RegistrationRuntime {
            may_dir: config.may_dir.clone(),
            cwd: config.cwd.clone(),
            db: config.db.clone(),
            ask_user_broker: config.ask_user_broker,
        };
        let daemon_socket = crate::DaemonPaths::new(config.may_dir.clone()).socket();

        let (task, task_queue) = crate::agent::task_channel();
        tokio::spawn(async move {
            while let Some(request) = task_queue.next().await {
                let result =
                    Box::pin(task_runtime.create_task_from_tool_request(request.args.clone()))
                        .await;
                let _ = request.respond(result);
            }
        });

        let browser = if config.browser_config.enabled {
            let browser_service = BrowserServiceRuntime {
                browser_config: config.browser_config,
                may_dir: config.may_dir,
                db: config.db.clone(),
            };
            let (broker, queue) = crate::agent::browser_channel();
            tokio::spawn(async move {
                while let Some(request) = queue.next().await {
                    let result =
                        handle_browser_request(&browser_service, request.args.clone()).await;
                    let _ = request.respond(result);
                }
            });
            Some(broker)
        } else {
            None
        };

        let (register_skills, register_skills_queue) =
            crate::agent::register_tool::skills_channel();
        tokio::spawn(async move {
            while let Some(request) = register_skills_queue.next().await {
                let result =
                    handle_register_skills_request(&registration, request.args.clone()).await;
                let _ = request.respond(result);
            }
        });

        // Exec mode has no in-process daemon, so tunnel registrations go
        // through the running daemon's REST API over its unix socket.
        let (tunnel, tunnel_queue) = crate::agent::tunnel_tool::channel();
        tokio::spawn(async move {
            while let Some(request) = tunnel_queue.next().await {
                let result = handle_exec_tunnel_request(&daemon_socket, request.args.clone()).await;
                let _ = request.respond(result);
            }
        });

        Ok(Self {
            task,
            browser,
            register_skills,
            tunnel,
        })
    }
}

/// Forwards a `tunnel` command request to the running daemon's REST API;
/// `may exec` has no in-process daemon to register with.
async fn handle_exec_tunnel_request(
    socket_path: &Path,
    args: crate::agent::tunnel_tool::TunnelRequest,
) -> Result<crate::agent::tunnel_tool::TunnelResult, String> {
    let client = crate::client::DaemonClient::new(socket_path.to_path_buf());
    let response: crate::types::TunnelRegisterResponse = client
        .post(
            "/api/tunnels",
            &crate::types::TunnelRegisterRequest {
                session_id: args.session_id,
                url: args.url,
            },
        )
        .await
        .map_err(|error| {
            format!("tunnel needs the running May daemon ({error}); start it with `may daemon`")
        })?;
    Ok(crate::agent::tunnel_tool::TunnelResult {
        id: response.id,
        url: response.url,
        path: response.path,
        local_url: response.local_url,
    })
}

async fn handle_browser_request(
    browser_service: &BrowserServiceRuntime,
    request: BrowserRequest,
) -> Result<BrowserResult, BrowserToolError> {
    let session_id = request.session_id;
    if !browser_service.browser_config.enabled {
        return Err(BrowserToolError::request_failed(
            "browser command is unavailable because browser automation is disabled in settings",
        ));
    }

    let browser_not_running_error = || {
        BrowserToolError::request_failed(
            "browser is not running; call browser open before browser cdp-endpoint or browser read",
        )
    };

    match request.args {
        crate::agent::BrowserArgs::Status => {
            let status = match browser_service_status(browser_service.socket_path().as_path()).await
            {
                Ok(Some(status)) => Some(status),
                Ok(None) | Err(_) => Some(
                    ensure_browser_service_started(
                        browser_service.may_dir.as_path(),
                        &browser_service.browser_config,
                    )
                    .await
                    .map_err(BrowserToolError::request_failed)?,
                ),
            };
            Ok(BrowserResult {
                running: status.as_ref().is_some_and(|item| item.running),
                cdp_endpoint: status.and_then(|item| {
                    if item.running {
                        item.cdp_endpoint
                    } else {
                        None
                    }
                }),
                page: None,
            })
        }
        crate::agent::BrowserArgs::Start => {
            let status = ensure_browser_service_started(
                browser_service.may_dir.as_path(),
                &browser_service.browser_config,
            )
            .await
            .map_err(BrowserToolError::request_failed)?;
            Ok(BrowserResult {
                running: true,
                cdp_endpoint: status.cdp_endpoint,
                page: None,
            })
        }
        crate::agent::BrowserArgs::Stop => {
            stop_browser_service(
                browser_service.socket_path().as_path(),
                browser_service.browser_config.port,
            )
            .await
            .map_err(BrowserToolError::request_failed)?;
            Ok(BrowserResult {
                running: false,
                cdp_endpoint: None,
                page: None,
            })
        }
        crate::agent::BrowserArgs::CdpEndpoint => {
            let Some(status) = browser_service_status(browser_service.socket_path().as_path())
                .await
                .map_err(BrowserToolError::request_failed)?
            else {
                return Err(browser_not_running_error());
            };
            if !status.running {
                return Err(browser_not_running_error());
            }
            Ok(BrowserResult {
                running: true,
                cdp_endpoint: status.cdp_endpoint,
                page: None,
            })
        }
        crate::agent::BrowserArgs::Read {
            url,
            detail,
            screenshot,
        } => {
            let options = crate::agent::BrowserArgs::read_options(detail, screenshot);
            let request = BrowserServiceRequest::Read { url, options };
            let Some(status) = browser_service_status(browser_service.socket_path().as_path())
                .await
                .map_err(BrowserToolError::request_failed)?
            else {
                return Err(browser_not_running_error());
            };
            if !status.running {
                return Err(browser_not_running_error());
            }
            let response = query_browser_service(browser_service.socket_path().as_path(), &request)
                .await
                .map_err(BrowserToolError::request_failed)?;
            match response {
                Some(BrowserServiceResponse::ReadOk { payload }) => {
                    let session_paths =
                        resolve_browser_session_paths(browser_service, session_id.as_str())
                            .await
                            .map_err(BrowserToolError::request_failed)?;
                    let session_ids = browser_service
                        .db
                        .session_ids(session_id.as_str())
                        .await
                        .map_err(|error| BrowserToolError::request_failed(error.to_string()))?;
                    let page = persist_browser_page_capture(
                        session_id.as_str(),
                        &session_paths,
                        session_ids.allocator(),
                        *payload,
                    )
                    .await
                    .map_err(|error| BrowserToolError::request_failed(error.to_string()))?;
                    Ok(BrowserResult {
                        running: true,
                        cdp_endpoint: status.cdp_endpoint,
                        page: Some(page),
                    })
                }
                Some(BrowserServiceResponse::Error { message }) => {
                    Err(BrowserToolError::request_failed(message))
                }
                Some(BrowserServiceResponse::Ok { .. }) => Err(BrowserToolError::request_failed(
                    "browser service returned status payload for read request",
                )),
                Some(BrowserServiceResponse::Stopped) | None => Err(
                    BrowserToolError::request_failed("browser service stopped while reading page"),
                ),
            }
        }
    }
}

/// The [`crate::session::SessionPaths`] a browser request by `session_id`
/// resolves to: the session's own store paths when it names a session, the
/// delegated worker's delegate-dir paths when it names one of a bot's
/// workers — the worker id stands in for the session id everywhere the
/// browser persists by it.
pub(crate) async fn browser_session_paths(
    db: &crate::db::ChatDb,
    may_dir: &std::path::Path,
    session_id: &str,
) -> Result<crate::session::SessionPaths, String> {
    match db.get_session(session_id).await {
        Ok(Some(session)) => {
            let store = SessionStore::new(MayHomePaths::new(may_dir.to_path_buf()));
            Ok(store.session_paths(session_id, session.profile_id.as_deref()))
        }
        Ok(None) => db
            .get_bot_delegate(session_id)
            .await
            .map_err(|error| session_error_text("failed to load session ", session_id, &error))?
            .map(|delegate| {
                crate::session::SessionPaths::new(
                    MayHomePaths::new(may_dir.to_path_buf())
                        .bot_paths(&delegate.bot_id)
                        .delegate_dir(session_id),
                )
            })
            .ok_or_else(|| session_not_found_text(session_id)),
        Err(error) => Err(session_error_text(
            "failed to load session ",
            session_id,
            &error,
        )),
    }
}

async fn resolve_browser_session_paths(
    runtime: &BrowserServiceRuntime,
    session_id: &str,
) -> Result<crate::session::SessionPaths, String> {
    let session_paths = browser_session_paths(&runtime.db, &runtime.may_dir, session_id).await?;
    tokio::fs::create_dir_all(session_paths.root())
        .await
        .map_err(|error| {
            format!(
                "failed to create session root {}: {error}",
                session_paths.root().display()
            )
        })?;
    Ok(session_paths)
}

async fn handle_register_skills_request(
    runtime: &RegistrationRuntime,
    request: RegisterRequest,
) -> Result<RegisterResult, String> {
    handle_register_request(
        runtime,
        request,
        "skill",
        "skills",
        |skills_dir, source| async move {
            let manager = SkillManager::from_skills_dir(skills_dir);
            let info = manager
                .register_from_local_path(&source)
                .await
                .map_err(|error| {
                    format!(
                        "failed to register skill from {}: {error}",
                        source.display()
                    )
                })?;
            Ok(vec![info.dir_name])
        },
    )
    .await
}

async fn handle_register_request<F, Fut>(
    runtime: &RegistrationRuntime,
    request: RegisterRequest,
    source_label: &str,
    target_dir_name: &str,
    register: F,
) -> Result<RegisterResult, String>
where
    F: FnOnce(PathBuf, PathBuf) -> Fut,
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    let source = resolve_registration_source_path(runtime.cwd.as_path(), &request.path).await?;
    let target_dir =
        resolve_registration_target_dir(runtime, request.session_id.as_str(), target_dir_name)
            .await?;
    request_registration_approval(
        runtime,
        request.session_id.as_str(),
        source.as_path(),
        source_label,
        target_dir_name,
    )
    .await?;
    Ok(RegisterResult {
        registered: register(target_dir, source).await?,
    })
}

async fn resolve_registration_target_dir(
    runtime: &RegistrationRuntime,
    session_id: &str,
    target_dir_name: &str,
) -> Result<PathBuf, String> {
    let session = runtime
        .db
        .get_session(session_id)
        .await
        .map_err(|error| session_error_text("failed to load session ", session_id, &error))?
        .ok_or_else(|| session_not_found_text(session_id))?;
    let store = SessionStore::new(MayHomePaths::new(runtime.may_dir.clone()));
    let session_paths = store.session_paths(session_id, session.profile_id.as_deref());
    tokio::fs::create_dir_all(session_paths.root())
        .await
        .map_err(|error| {
            format!(
                "failed to create session root {}: {error}",
                session_paths.root().display()
            )
        })?;
    Ok(session_paths.home_root().join(target_dir_name))
}

async fn resolve_registration_source_path(cwd: &Path, raw_path: &str) -> Result<PathBuf, String> {
    let path = raw_path.trim();
    if path.is_empty() {
        return Err("registration path must not be empty".to_string());
    }

    let candidate = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        cwd.join(path)
    };
    let canonical = tokio::fs::canonicalize(&candidate).await.map_err(|error| {
        format!(
            "failed to resolve registration path {}: {error}",
            candidate.display()
        )
    })?;
    let project_root = tokio::fs::canonicalize(cwd)
        .await
        .map_err(|error| format!("failed to resolve project root {}: {error}", cwd.display()))?;

    if !canonical.starts_with(&project_root) {
        return Err(format!(
            "registration path must be inside project root {}",
            project_root.display()
        ));
    }

    Ok(canonical)
}

async fn request_registration_approval(
    runtime: &RegistrationRuntime,
    session_id: &str,
    source: &Path,
    source_label: &str,
    target_dir_name: &str,
) -> Result<(), String> {
    let question =
        build_registration_approval_message(session_id, source, source_label, target_dir_name);
    let response = runtime
        .ask_user_broker
        .request(AskUserRequestPayload {
            session_id: session_id.to_string(),
            request: AskUserArgs {
                question: None,
                option: Vec::new(),
                multi_select: false,
                questions: vec![Question {
                    section: "registration".to_string(),
                    question,
                    option: vec!["approve".to_string(), "deny".to_string()],
                    multi_select: false,
                }],
            },
        })
        .await
        .map_err(|error| error.to_string())?;

    let approved = response.into_iter().any(|answer| match answer.answer {
        AnswerValue::Selected(values) => values
            .iter()
            .any(|value| value.eq_ignore_ascii_case("approve")),
        AnswerValue::Custom(value) => value.eq_ignore_ascii_case("approve"),
        AnswerValue::Skipped => unreachable!("May never produces a skipped answer"),
    });
    if approved {
        Ok(())
    } else {
        Err("user denied registration request".to_string())
    }
}

fn build_registration_approval_message(
    session_id: &str,
    source: &Path,
    source_label: &str,
    target_dir_name: &str,
) -> String {
    format!(
        "Session {session_id} requests registering {source_label} from {} into this session's {target_dir_name}. Approve?",
        source.display()
    )
}

fn session_error_text(prefix: &str, session_id: &str, error: &impl std::fmt::Display) -> String {
    format!("{prefix}{session_id}: {error}")
}

fn session_not_found_text(session_id: &str) -> String {
    format!("session not found: {session_id}")
}

async fn browser_service_status(
    socket_path: &Path,
) -> Result<Option<BrowserServiceStatus>, String> {
    let request = BrowserServiceRequest::Status;
    match query_browser_service(socket_path, &request).await? {
        Some(BrowserServiceResponse::Ok { payload }) => Ok(Some(payload)),
        Some(BrowserServiceResponse::Stopped) | None => Ok(None),
        Some(BrowserServiceResponse::Error { message }) => Err(message),
        Some(BrowserServiceResponse::ReadOk { .. }) => {
            Err("browser service returned page payload for status request".to_string())
        }
    }
}

async fn ensure_browser_service_started(
    may_dir: &Path,
    _browser_config: &BrowserConfig,
) -> Result<BrowserServiceStatus, String> {
    let request = BrowserServiceRequest::EnsureStarted;
    let socket_path = crate::session::MayHomePaths::new(may_dir.to_path_buf())
        .browser_dir()
        .join("runtime.sock");

    if let Some(response) = query_browser_service(&socket_path, &request).await? {
        return match response {
            BrowserServiceResponse::Ok { payload } if payload.running => Ok(payload),
            BrowserServiceResponse::Ok { .. } | BrowserServiceResponse::Stopped => {
                Err("browser service returned a stopped state".to_string())
            }
            BrowserServiceResponse::Error { message } => Err(message),
            BrowserServiceResponse::ReadOk { .. } => {
                Err("browser service returned page payload for startup request".to_string())
            }
        };
    }

    let current_exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = tokio::process::Command::new(current_exe);
    command
        .arg("browser")
        .arg("service")
        .arg("--socket")
        .arg(socket_path.as_os_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command.spawn().map_err(|error| error.to_string())?;

    let mut last_error = None;
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        match query_browser_service(&socket_path, &request).await {
            Ok(Some(BrowserServiceResponse::Ok { payload })) if payload.running => {
                return Ok(payload);
            }
            Ok(Some(BrowserServiceResponse::Error { message })) => last_error = Some(message),
            Ok(Some(BrowserServiceResponse::Stopped)) => {
                last_error = Some("browser service stopped before startup completed".to_string());
            }
            Ok(Some(BrowserServiceResponse::ReadOk { .. })) => {
                last_error =
                    Some("browser service returned page payload for startup request".to_string());
            }
            Ok(None | Some(BrowserServiceResponse::Ok { .. })) => {}
            Err(error) => last_error = Some(error),
        }
    }

    Err(last_error.unwrap_or_else(|| "browser service did not become ready".to_string()))
}

async fn stop_browser_service(socket_path: &Path, _port: u16) -> Result<(), String> {
    let request = BrowserServiceRequest::Stop;
    match query_browser_service(socket_path, &request).await? {
        Some(BrowserServiceResponse::Ok { .. } | BrowserServiceResponse::Stopped) | None => Ok(()),
        Some(BrowserServiceResponse::Error { message }) => Err(message),
        Some(BrowserServiceResponse::ReadOk { .. }) => {
            Err("browser service returned page payload for stop request".to_string())
        }
    }
}

async fn query_browser_service(
    socket_path: &Path,
    request: &BrowserServiceRequest,
) -> Result<Option<BrowserServiceResponse>, String> {
    let mut stream = match tokio::net::UnixStream::connect(socket_path).await {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.to_string()),
    };
    let payload = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
    tokio::io::AsyncWriteExt::write_all(&mut stream, &payload)
        .await
        .map_err(|error| error.to_string())?;
    tokio::io::AsyncWriteExt::shutdown(&mut stream)
        .await
        .map_err(|error| error.to_string())?;
    let mut response_bytes = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response_bytes)
        .await
        .map_err(|error| error.to_string())?;
    serde_json::from_slice(&response_bytes)
        .map(Some)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::browser_session_paths;

    /// A browser request by a delegated worker resolves to the worker's
    /// delegate dir under the owning bot's paths, while a session id still
    /// resolves to the session store — and an unknown id fails.
    #[tokio::test]
    async fn browser_session_paths_resolve_delegate_dirs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let may_dir = temp.path().join("may");
        let db = crate::db::ChatDb::open(&temp.path().join("history.db"))
            .await
            .expect("db");
        db.create_bot(crate::db::NewBotRow {
            id: "bot-a",
            agent_id: "bot-agent",
            name: "Bot A",
            persona: None,
            model: None,
            profile_id: None,
            enabled: true,
            approval_policy: &may_protocol::bot::BotApprovalPolicy::default(),
        })
        .await
        .expect("bot");
        db.create_bot_delegate(crate::db::NewBotDelegate {
            agent_id: "worker-1",
            bot_id: "bot-a",
            name: "Worker",
            definition: "general",
            work_dir: "/tmp/worker-1",
            granted_worktrees: &[],
        })
        .await
        .expect("delegate");

        let paths = browser_session_paths(&db, &may_dir, "worker-1")
            .await
            .expect("delegate paths");
        let expected = crate::session::SessionPaths::new(
            crate::session::MayHomePaths::new(may_dir.clone())
                .bot_paths("bot-a")
                .delegate_dir("worker-1"),
        );
        assert_eq!(paths.root(), expected.root());

        assert!(
            browser_session_paths(&db, &may_dir, "never-existed")
                .await
                .is_err(),
            "an unknown id fails"
        );
    }
}
