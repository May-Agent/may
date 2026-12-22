#![cfg_attr(test, allow(clippy::disallowed_methods))]
//! May TUI - Terminal interface for May agent.
//!
//! Architecture:
//! - Main thread: Handles UI rendering and terminal events only
//! - Background tasks: Run agent processing, send events via channels
//! - Communication: All through `async_channel` (runtime-agnostic)
//!
//! Module layout:
//! - [`cli`]: argv parsing, [`cli::CliMode`] dispatch enum, and all
//!   subcommand argument structs.
//! - [`browser`]: `may browser` implementation (browser service daemon,
//!   CDP fetching, stdout JSON rendering).
//! - `main.rs` (this file): entry point, logging setup, exec subcommand,
//!   one-shot subcommand, and the long-lived TUI event loop.

mod browser;
mod cli;
mod exec;
mod oneshot;
mod update;

use std::future::Future;
use std::io;
use std::io::Write as _;
use std::mem;
use std::panic;

use aither_agent::{AgentEvent, OutputKind, TimedEvent};
use anyhow::Context;
use askama::Template as _;

use crate::browser::run_browser;
use crate::cli::{CliMode, parse_cli_mode_from_env};
use crate::exec::run_exec;
use crate::oneshot::run_oneshot;
use crate::update::run_update;

use async_channel::TryRecvError;
use crossterm::{
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, KeyCode, KeyModifiers, KeyboardEnhancementFlags,
        MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    style::{Color, Print, ResetColor, SetForegroundColor},
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
        disable_raw_mode, enable_raw_mode,
    },
};
use executor_core::tokio::TokioGlobal;
use executor_core::{DefaultExecutor, spawn, try_init_global_executor};
use ratatui::Terminal;
use ratatui::backend::Backend;
use ratatui::backend::CrosstermBackend;
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

use may_agent::agent::{AgentHandle, AgentWorker, TuiEvent};
use may_agent::client::HoldReason;
use may_agent::tui::runtime::{
    AssistantReply, QueuedRunStart, ResponseCommit, RuntimeDeps, TitleGenContext, TurnEnd,
    discard_ephemeral_session,
};
use may_agent::tui::{App, AppEvent, EventHandler, SendAction, ui};
use may_agent::{MayMcpServerConfig, McpManager, SkillManager};

const PANIC_MESSAGE: &str = include_str!("../../texts/panic_message.txt");
const ERR_WORKER_BUSY: &str = include_str!("../../texts/agent_worker_busy.txt");

/// Header of a `/bug` or panic snapshot, rendered ahead of the ring dump.
#[derive(askama::Template)]
#[template(path = "bug_report.txt", escape = "none")]
struct BugReportHeader<'a> {
    version: &'a str,
    timestamp: &'a str,
    os: &'a str,
    arch: &'a str,
    session_id: &'a str,
    mode: &'a str,
}

/// Copy an optional device code to the system clipboard and open `url` in the
/// user's browser off the UI event loop.
fn open_url_in_background(url: String, clipboard_code: Option<String>) {
    blocking::unblock(move || {
        if let Some(code) = clipboard_code
            && !code.is_empty()
            && let Ok(mut clipboard) = arboard::Clipboard::new()
            && let Err(e) = clipboard.set_text(&code)
        {
            tracing::warn!("Failed to copy code to clipboard: {e}");
        }
        if let Err(e) = open::that(&url) {
            tracing::warn!("Failed to open URL in browser: {e}");
        }
    })
    .detach();
}

/// `/bug`: dump the session context and the recent log ring to a new file
/// under `~/.may/bugs` off the UI event loop, reporting completion via `AppEvent`.
fn spawn_bug_snapshot(
    app: &App,
    log_ring: may_agent::log_ring::LogRingHandle,
    event_tx: may_agent::tui::event::EventSender,
) {
    let bugs_dir = app.session_manager.may_dir().join("bugs");
    let timestamp = jiff::Timestamp::now().to_string();
    let header_res = BugReportHeader {
        version: env!("CARGO_PKG_VERSION"),
        timestamp: timestamp.as_str(),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        session_id: app
            .session_manager
            .current()
            .map_or("none", |session| session.id.as_str()),
        mode: app.mode.name(),
    }
    .render()
    .context("Failed to render the bug report header");
    let path = bugs_dir.join(format!("bug-{}.log", jiff::Timestamp::now().as_second()));
    blocking::unblock(move || {
        let result = match header_res {
            Ok(header) => log_ring
                .dump_to(&path, &header)
                .map(|()| {
                    tracing::info!(path = %path.display(), "bug snapshot written");
                    path
                })
                .map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let _ = event_tx.try_send(AppEvent::BugSnapshotWritten(result));
    })
    .detach();
}

/// Stack every tokio worker gets. Spawned threads default to the pthread
/// stack — 512 KiB on macOS (Linux gives ~8 MiB) — and a terminal-bound
/// command polls its whole chain on one stack: `subagent` reaches
/// `route_model` → `generate` → `respond` → hyper nested inside the IPC
/// call inside the parent run, which aborts debug builds with a stack
/// overflow. Workers get the main thread's own budget.
const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

fn ensure_rustls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn tokio_runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(WORKER_STACK_BYTES)
        .build()
}

fn main() -> anyhow::Result<std::process::ExitCode> {
    // Under the name `tasks` (the daemon's `~/.may/bin/tasks` link) this
    // executable is the `tasks` command.
    if may_agent::daemon::lifecycle::invoked_as_tasks(std::env::args_os().next().as_deref()) {
        return Ok(may_tasks::run(
            std::env::args_os()
                .skip(1)
                .map(|arg| arg.to_string_lossy().into_owned()),
        ));
    }
    // The permission helper instances the computer agent launches run this
    // same executable; they do their work and exit before anything else.
    #[cfg(target_os = "macos")]
    if let Some(code) = may_media::waterkit_permission::run_helper_entry_if_requested() {
        return Ok(code);
    }
    let runtime = tokio_runtime().context("failed to build the tokio runtime")?;
    // The computer agent's main thread services the run loop virtual
    // displays are built on; everything else runs on a thread of its own.
    #[cfg(target_os = "macos")]
    if matches!(parse_cli_mode_from_env(), CliMode::ComputerAgent { .. }) {
        may_agent::computer::main_thread::host(WORKER_STACK_BYTES, move || {
            runtime.block_on(async_main())
        })?;
        return Ok(std::process::ExitCode::SUCCESS);
    }
    runtime.block_on(async_main())?;
    Ok(std::process::ExitCode::SUCCESS)
}

/// Points this process's stderr at `path`, appending, so panics and the
/// error `main` returns land there too.
#[allow(
    clippy::disallowed_methods,
    reason = "runs synchronously in main() before starting the async runtime"
)]
fn redirect_stderr(path: &std::path::Path) -> anyhow::Result<()> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open the stderr log {}", path.display()))?;
    rustix::stdio::dup2_stderr(&file)
        .with_context(|| format!("redirect stderr to {}", path.display()))?;
    Ok(())
}

async fn async_main() -> anyhow::Result<()> {
    let _ = try_init_global_executor(TokioGlobal);
    ensure_rustls_provider();

    let cli_mode = parse_cli_mode_from_env();
    if let CliMode::Completion(shell) = cli_mode {
        io::stdout().write_all(&cli::completion_script(shell))?;
        return Ok(());
    }
    if let CliMode::ComputerAgent {
        stderr: Some(path), ..
    } = &cli_mode
    {
        redirect_stderr(path)?;
    }
    // The daemon's and the helper's stderr is their log file; their
    // diagnostics go there too.
    let is_server_mode = matches!(
        cli_mode,
        CliMode::Gui { .. }
            | CliMode::Rest(_)
            | CliMode::Daemon(cli::DaemonCommand::Run)
            | CliMode::ComputerAgent { .. }
    );

    // Diagnostics live in a bounded in-memory ring; `/bug` and the panic
    // hook dump it on demand under ~/.may/bugs.
    let (log_writer, log_ring) =
        may_agent::log_ring::LogRingHandle::new(may_agent::log_ring::DEFAULT_LOG_RING_CAPACITY);
    let env_filter = EnvFilter::from_default_env()
        .add_directive("may=info".parse()?)
        .add_directive("may_agent=debug".parse()?)
        .add_directive("aither_agent=debug".parse()?)
        .add_directive("aither_sandbox=info".parse()?)
        .add_directive("aither_cloud=debug".parse()?)
        .add_directive("aither_gemini=info".parse()?)
        .add_directive("aither_claude=info".parse()?)
        .add_directive("aither_openai=info".parse()?)
        // skyzen logs every endpoint error here (5xx at `error` with the cause
        // chain, 4xx at `warn`) before redacting a 5xx response body; it is
        // the only record of a 500's cause.
        .add_directive("skyzen_core=warn".parse()?);

    if is_server_mode {
        tracing_subscriber::registry()
            .with(fmt::layer().with_writer(log_writer).with_ansi(false))
            .with(
                fmt::layer()
                    .with_writer(io::stderr)
                    .with_ansi(std::io::IsTerminal::is_terminal(&io::stderr())),
            )
            .with(env_filter)
            .init();
    } else {
        tracing_subscriber::registry()
            .with(fmt::layer().with_writer(log_writer).with_ansi(false))
            .with(env_filter)
            .init();
    }

    // A panic dumps the panic message and the recent log to ~/.may/bugs
    // before the previous hook restores the terminal / prints the trace.
    let panic_ring = log_ring.clone();
    let previous_hook = panic::take_hook();
    panic::set_hook(Box::new(move |panic_info| {
        if let Ok(bugs_dir) = may_agent::MayConfig::may_dir().map(|dir| dir.join("bugs"))
            && let Err(error) = panic_ring.dump_to(
                &bugs_dir.join(format!("panic-{}.log", jiff::Timestamp::now().as_second())),
                &panic_info.to_string(),
            )
        {
            eprintln!("failed to write the panic log dump: {error}");
        }
        previous_hook(panic_info);
    }));

    // A fatal signal — an overflow never reaches the panic hook — dumps the
    // same ring to the same directory before the signal's usual outcome.
    // Forensics must not stop startup, so a failed install only warns.
    #[cfg(unix)]
    if let Ok(bugs_dir) = may_agent::MayConfig::may_dir().map(|dir| dir.join("bugs"))
        && let Err(error) = may_agent::crash_signal::install(log_ring.clone(), bugs_dir)
    {
        tracing::warn!("fatal-signal log dump not installed: {error}");
    }

    may_agent::startup::validate_configuration().await?;

    let resume = match &cli_mode {
        CliMode::Resume(args) => Some(args.clone()),
        _ => None,
    };
    let tui_args = match &cli_mode {
        CliMode::Tui(args) => args.clone(),
        _ => cli::TuiArgs::default(),
    };
    match cli_mode {
        CliMode::Completion(_) => unreachable!("handled before the configuration check"),
        CliMode::Mode(args) => return run_mode_command(args).await,
        CliMode::Gui { port } => return open_gui(port).await,
        CliMode::Rest(args) => return run_rest(args).await,
        CliMode::Daemon(command) => return run_daemon_command(command).await,
        CliMode::Update { channel } => return run_update(channel).await,
        CliMode::ComputerAgent { may_dir, .. } => {
            #[cfg(target_os = "macos")]
            {
                return may_agent::computer::agent::serve(&may_dir)
                    .await
                    .map_err(anyhow::Error::msg);
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = may_dir;
                return Err(anyhow::Error::msg("computer-agent needs macOS"));
            }
        }
        CliMode::Browser(args) => std::process::exit(run_browser(args).await?),
        CliMode::Exec(args) => std::process::exit(Box::pin(run_exec(args)).await?),
        CliMode::OneShot(args) => return run_oneshot(args).await,
        CliMode::Tui(_) | CliMode::Resume(_) => {}
    }

    // Set up panic hook to restore terminal state before panicking
    let default_hook = panic::take_hook();
    panic::set_hook(Box::new(move |panic_info| {
        // Best-effort terminal cleanup
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            EndSynchronizedUpdate,
            LeaveAlternateScreen,
            DisableBracketedPaste,
            DisableFocusChange,
            DisableMouseCapture,
            PopKeyboardEnhancementFlags
        );
        let _ = execute!(
            io::stderr(),
            SetForegroundColor(Color::Red),
            Print(PANIC_MESSAGE),
            ResetColor
        );
        default_hook(panic_info);
    }));

    // Prioritize interactive TUI rendering/input on macOS ahead of background builds.
    may_agent::tui::event::promote_thread_qos();

    // The band colour comes from the terminal's own colours: asked once,
    // on a blocking thread so the runtime keeps turning, before raw mode.
    let band_bg = blocking::unblock(may_agent::tui::ui::band::query_band_color).await;

    // Detect terminal image support (must be before raw mode)
    let image_support = may_agent::tui::ui::image::TerminalImageSupport::detect();

    // Setup terminal (alternate screen) with a 64 KiB buffered writer so
    // frame diffs flush in bulk instead of 1 KiB line-buffered writes.
    enable_raw_mode()?;
    let mut stdout = io::BufWriter::with_capacity(64 * 1024, io::stdout());
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange,
        EnableMouseCapture,
        // Keep REPORT_ALL_KEYS_AS_ESCAPE_CODES off: crossterm does not support
        // REPORT_ASSOCIATED_TEXT, so enabling it causes Kitty-protocol
        // terminals to encode IME candidate commits (e.g. pressing `1`) as raw
        // keycodes and drop the committed UTF-8 text.
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // The build this process starts from: an update replaces its file.
    let build = may_agent::daemon::lifecycle::ClientBuild::current()?;

    // Create app and run
    let result = Box::pin(run_app(
        &mut terminal,
        image_support,
        band_bg,
        log_ring,
        resume,
        tui_args,
        build.clone(),
    ))
    .await;

    // Cleanup terminal
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        EndSynchronizedUpdate,
        LeaveAlternateScreen,
        DisableBracketedPaste,
        DisableFocusChange,
        DisableMouseCapture,
        PopKeyboardEnhancementFlags
    )?;
    terminal.show_cursor()?;
    io::Write::flush(terminal.backend_mut())?;

    match result {
        Ok(LoopExit {
            relaunch: true,
            summary,
        }) => relaunch(&build, summary.as_ref()),
        Ok(LoopExit {
            summary: Some(exit),
            ..
        }) => {
            let mut stdout = io::stdout();
            if exit.agent_running {
                writeln!(
                    stdout,
                    "The agent keeps running in the daemon for this session."
                )?;
            }
            writeln!(
                stdout,
                "Resume this session with: may resume {}",
                exit.session_id
            )?;
            Ok(())
        }
        Ok(LoopExit { summary: None, .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Whether the main loop goes on after an event was handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopFlow {
    Continue,
    Quit,
}

/// What the exited TUI leaves the user at the shell: the session to resume
/// and whether its agent is still running in the daemon.
struct ExitSummary {
    session_id: String,
    agent_running: bool,
}

/// How the main loop ended.
struct LoopExit {
    /// The session the TUI leaves behind, when it reached the daemon.
    summary: Option<ExitSummary>,
    /// Whether the daemon runs a newer build than this process, whose
    /// executable on disk replaces it.
    relaunch: bool,
}

/// Replaces this process with the executable `build` started from, which an
/// update replaced: in the session it left, else with its own arguments. The
/// terminal is already restored. Returns only when starting it failed.
#[allow(
    clippy::disallowed_methods,
    reason = "replaces the current process via exec() after async runtime exit"
)]
fn relaunch(
    build: &may_agent::daemon::lifecycle::ClientBuild,
    summary: Option<&ExitSummary>,
) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt as _;

    let mut command = std::process::Command::new(build.executable());
    match summary {
        Some(summary) => command.args(["resume", &summary.session_id]),
        None => command.args(std::env::args_os().skip(1)),
    };
    let error = command.exec();
    Err(anyhow::Error::new(error).context(format!(
        "May was updated but its new build could not be started from {}",
        build.executable().display()
    )))
}

async fn run_mode_command(args: cli::ModeCliArgs) -> anyhow::Result<()> {
    #[derive(serde::Deserialize)]
    struct ModeResponse {
        id: String,
        runtime: may_agent::client::SessionRuntimeSnapshot,
    }
    let config = may_agent::config::MayConfig::load()
        .await
        .unwrap_or_default();
    let execution_mode = args.execution_mode.resolve(&config)?;
    let paths = may_agent::daemon::DaemonPaths::user()?;
    let client = may_agent::daemon::lifecycle::ensure_running(&paths, |line| {
        let _ = writeln!(io::stderr(), "[may] {line}");
    })
    .await?;
    let session: ModeResponse = client
        .patch(
            &format!("/api/sessions/{}", args.session_id),
            &serde_json::json!({ "executionMode": execution_mode }),
        )
        .await?;
    writeln!(
        io::stdout(),
        "{}: {}",
        session.id,
        session.runtime.execution_mode
    )?;
    Ok(())
}

/// Draw one TUI frame inside a DEC 2026 synchronized-update bracket so
/// terminal preemption mid-write never presents a torn frame.
fn draw_frame<B: Backend + io::Write>(
    terminal: &mut Terminal<B>,
    app: &mut App,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let draw_result = terminal.draw(|frame| ui::render(frame, app)).map(|_| ());
    let end_result = queue!(terminal.backend_mut(), EndSynchronizedUpdate);
    let flush_result = io::Write::flush(terminal.backend_mut());
    draw_result?;
    end_result?;
    flush_result?;
    Ok(())
}

/// Target frame cadence (~60 Hz) for coalescing streaming deltas and continuous
/// mouse-move/scroll bursts while discrete keystrokes still draw immediately.
const FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(16);

/// Maximum queued terminal/app events drained and coalesced before one draw.
const MAX_TERMINAL_DRAIN: usize = 256;

/// Maximum queued agent events drained in one burst before yielding to render.
const MAX_AGENT_DRAIN: usize = 128;

/// Time budget for draining ready agent deltas in a single event-loop turn.
const AGENT_DRAIN_BUDGET: std::time::Duration = std::time::Duration::from_millis(8);

/// Whether `event` is a turn milestone that should bypass the 16 ms frame
/// pacing window and draw immediately.
const fn is_urgent_agent_event(event: &TuiEvent) -> bool {
    !matches!(
        event,
        TuiEvent::Stage(_)
            | TuiEvent::Agent(Ok(TimedEvent {
                event: AgentEvent::BlockDelta { .. }
                    | AgentEvent::ToolCallDelta { .. }
                    | AgentEvent::RequestStarted { .. }
                    | AgentEvent::RequestEnded { .. },
                ..
            }))
    )
}

async fn run_app<B: Backend + io::Write>(
    terminal: &mut Terminal<B>,
    image_support: Option<may_agent::tui::ui::image::TerminalImageSupport>,
    band_bg: Option<ratatui::style::Color>,
    log_ring: may_agent::log_ring::LogRingHandle,
    resume: Option<cli::ResumeArgs>,
    tui_args: cli::TuiArgs,
    build: may_agent::daemon::lifecycle::ClientBuild,
) -> anyhow::Result<LoopExit>
where
    B::Error: Send + Sync + 'static,
{
    let mut events = EventHandler::new();
    let mut app = App::new(events.sender(), image_support).await?;
    app.band_bg = band_bg;
    app.session_manager.set_launch(tui_args.launch);
    let resolved_execution_mode = tui_args
        .execution_mode
        .as_ref()
        .map(|mode| mode.resolve(&app.config))
        .transpose()?;
    app.session_manager
        .set_execution_mode_override(resolved_execution_mode);
    let mut worker: Option<AgentWorker> = None;

    tracing::info!("=== MAY STARTUP - channels created ===");

    // Load MCP configuration and connect to servers
    let mut mcp_manager = McpManager::load()
        .await
        .context("failed to load MCP config")?;

    // Connect to all configured MCP servers
    if mcp_manager.has_servers() {
        let results = mcp_manager.connect_all(&DefaultExecutor).await;
        for (name, result) in results {
            match result {
                Ok(()) => tracing::info!("Connected to MCP server: {}", name),
                Err(e) => tracing::warn!("Failed to connect to MCP server {}: {}", name, e),
            }
        }
    }

    // Update app's MCP server list
    app.mcp_servers = mcp_manager.server_info();

    let runtime_deps = RuntimeDeps::new(may_agent::agent::ToolEnvironmentCache::spawn());

    // Agents run in the May daemon; the TUI is its client. Starting or
    // replacing the daemon shows on the status line meanwhile.
    app.set_status("Connecting to the May daemon…");
    draw_frame(terminal, &mut app)?;
    let paths = may_agent::daemon::DaemonPaths::user()?;
    let runtime_deps = match may_agent::daemon::lifecycle::ensure_running(&paths, |message| {
        app.set_status(message);
        let _ = draw_frame(terminal, &mut app);
    })
    .await
    {
        Ok(client) => {
            app.set_status("Loading profiles…");
            draw_frame(terminal, &mut app)?;
            app.btw_daemon = Some(client.clone());
            if let Ok(health) = client.health().await {
                app.daemon_addr = health.local_listener;
            }
            may_agent::tui::remote::spawn_build_watch(
                client.clone(),
                build.clone(),
                events.sender(),
            );
            app.session_manager.attach_daemon(client.clone());
            app.index_loading = true;
            let pre_session_index = Some(may_agent::tui::remote::spawn_index_coverage(
                client.clone(),
                app.cwd.clone(),
                events.sender(),
            ));
            if let Ok(profiles) = client
                .get::<Vec<may_agent::profile::ProfileInfo>>("/api/profiles")
                .await
            {
                // The TUI lands on the built-in Build profile by default.
                app.current_profile_id = profiles
                    .iter()
                    .find(|profile| {
                        profile.slug.as_deref() == Some(may_agent::profile::BUILD_PROFILE_SLUG)
                    })
                    .or_else(|| profiles.first())
                    .map(|p| p.id.clone());
                if let Some(ref profile_id) = app.current_profile_id {
                    app.session_manager.set_current_profile(profile_id.clone());
                }
                app.profiles = profiles;
            }
            (runtime_deps.with_daemon(client), pre_session_index)
        }
        Err(error) => {
            return Err(anyhow::anyhow!("the May daemon is unavailable: {error}"));
        }
    };
    let (runtime_deps, pre_session_index) = runtime_deps;

    // The session `may resume` names, or the most recently active one when
    // `may resume` stands alone.
    let mut pending_resume: Option<may_agent::SessionId> = match &resume {
        Some(cli::ResumeArgs { session: Some(id) }) => {
            Some(may_agent::SessionId::from_string(id.clone()))
        }
        Some(cli::ResumeArgs { session: None }) => app
            .session_manager
            .list_sessions()
            .await?
            .into_iter()
            .filter(|session| !session.archived)
            .max_by_key(|session| session.updated_at)
            .map(|session| session.id),
        None => None,
    };
    if resume.is_some() && pending_resume.is_none() {
        app.set_status("No session to resume; starting a new one");
    }

    // Only start a session if configuration is complete. A resumed session
    // loads regardless: it carries its own model.
    let mut worker_build = None;
    if let Some(session_id) = pending_resume.take() {
        app.set_status("Resuming session…");
        draw_frame(terminal, &mut app)?;
        let build = resume_into_session(&mut app, &mut worker, &runtime_deps, &session_id)
            .await
            .with_context(|| format!("cannot resume session {}", session_id.as_str()))?;
        worker_build = Some(WorkerBuild {
            purpose: WorkerBuildPurpose::Session,
            build,
        });
    } else if app.is_configured() {
        app.set_status("Starting session…");
        draw_frame(terminal, &mut app)?;
        if let Err(e) = runtime_deps.begin_new_session(&mut app, &mut worker).await {
            report_startup_failure(&mut app, &e);
        }
    }
    app.status = None;

    // Main event loop - only receives from channels, never blocks on agent processing
    main_event_loop(
        &mut app,
        &mut worker,
        worker_build,
        pre_session_index,
        &mut events,
        terminal,
        runtime_deps,
        &mut mcp_manager,
        log_ring,
    )
    .await
}

/// Load `session_id` as the TUI's session and adopt its profile, so session
/// pickers and profile-scoped lookups agree with what is open.
async fn resume_into_session(
    app: &mut App,
    worker: &mut Option<AgentWorker>,
    runtime_deps: &RuntimeDeps,
    session_id: &may_agent::SessionId,
) -> Result<may_agent::tui::runtime::PendingWorkerBuild, may_agent::tui::runtime::TuiRuntimeError> {
    let build = runtime_deps
        .begin_load_session(app, worker, session_id)
        .await?;
    if let Some(profile_id) = app
        .session_manager
        .current()
        .and_then(|session| session.profile_id.clone())
    {
        app.session_manager.set_current_profile(profile_id.clone());
        app.current_profile_id = Some(profile_id);
    }
    Ok(build)
}

/// Why the event loop is building an agent worker; decides how its outcome
/// is reported.
#[derive(Debug, Clone, Copy)]
enum WorkerBuildPurpose {
    /// A user-requested new, loaded or materialized session; failure ends the
    /// TUI.
    Session,
    /// A user-requested model switch; failure keeps the current worker.
    SwitchModel,
    /// A saved config change to what the agent is built from; failure keeps
    /// the current worker.
    Reconfigure,
}

/// A worker build in flight, raced by the event loop against its queues so
/// prompts raised while preparing tool environments are answered.
struct WorkerBuild {
    purpose: WorkerBuildPurpose,
    build: may_agent::tui::runtime::PendingWorkerBuild,
}

/// The first turn of a session whose worker is still being built: already
/// shown, handed to the worker once it exists (`turn` is then `None`).
/// Messages sent meanwhile stay in the local queue and reach the daemon only
/// once the turn has started there, so none of them runs ahead of it.
struct HeldTurn {
    turn: Option<may_agent::agent::RemoteTurn>,
    behind: Vec<may_agent::tui::queue::PendingMessage>,
}

fn report_startup_failure(app: &mut may_agent::tui::App, error: &impl std::fmt::Display) {
    tracing::warn!("Initial session start failed: {}", error);
    app.mode = may_agent::tui::AppMode::Chat;
    app.set_status(format!(
        "Session start failed: {error} (open /config to fix provider/model)"
    ));
}

/// Applies a finished worker build to the app.
async fn finish_worker_build(
    app: &mut may_agent::tui::App,
    worker: &mut Option<AgentWorker>,
    finished: WorkerBuild,
    built: Result<AgentWorker, may_agent::tui::runtime::TuiRuntimeError>,
) -> anyhow::Result<()> {
    let WorkerBuild { purpose, build } = finished;
    let built = match (purpose, built) {
        (WorkerBuildPurpose::Reconfigure, Err(error)) => {
            // Settled either way: the failure is reported once, not retried
            // on every loop pass.
            app.worker_settings = build.settings().clone();
            app.chat
                .push_error(&format!("Failed to apply the saved settings: {error}"));
            return Ok(());
        }
        (_, Ok(built)) => built,
        (WorkerBuildPurpose::Session, Err(error)) => return Err(error.into()),
        (WorkerBuildPurpose::SwitchModel, Err(error)) => {
            app.chat
                .push_error(&format!("Failed to switch model: {error}"));
            return Ok(());
        }
    };
    RuntimeDeps::install_worker(app, worker, &build, built);
    if matches!(purpose, WorkerBuildPurpose::SwitchModel) {
        let model = build.model().to_string();
        tracing::info!("Switched model to: {}", model);
        app.set_status(format!("Model: {model}"));
        if let Err(e) = app.session_manager.set_current_model(model.clone()).await {
            tracing::warn!("Failed to save model to session: {}", e);
        }
        app.config.last_model = Some(
            model
                .parse::<may_agent::ModelSelector>()
                .expect("interactive model switch must persist a valid provider::model selector"),
        );
        if let Err(e) = app.config.clone().save().await {
            tracing::warn!("Failed to save config: {}", e);
        }
    }
    Ok(())
}

/// The main event loop - handles terminal events and channel messages.
///
/// This loop NEVER directly calls `agent.run()` or `stream.next()` - all agent processing
/// happens in background tasks that communicate via channels.
#[allow(clippy::too_many_arguments)]
async fn main_event_loop<B: Backend + io::Write>(
    app: &mut App,
    worker: &mut Option<AgentWorker>,
    mut worker_build: Option<WorkerBuild>,
    mut pre_session_index: Option<executor_core::AnyExecutorTask<()>>,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
    runtime_deps: RuntimeDeps,
    mcp_manager: &mut McpManager,
    log_ring: may_agent::log_ring::LogRingHandle,
) -> anyhow::Result<LoopExit>
where
    B::Error: Send + Sync + 'static,
{
    // Set when the daemon runs a newer build than this process.
    let mut relaunching = false;
    // Handle to a running agent task (if any)
    let mut agent_handle: Option<AgentHandle> = None;

    // Whether a run is left in flight in the daemon when the loop exits.
    let mut agent_left_running = false;

    // Handle to a `/context` measurement (deferred behind any running turn)
    let mut context_handle: Option<AgentHandle> = None;

    // For title generation
    let mut pending_title_gen: Option<TitleGenContext> = None;
    let mut held_turn: Option<HeldTurn> = None;
    // The busy status shows once per episode of another run holding the session.
    let mut busy_elsewhere_notified = false;
    let mut assistant_response = AssistantReply::default();
    // Daemon-held prompts already shown, so a prompt answered moments ago is
    // not reopened before the daemon clears it.
    let mut shown_prompts = std::collections::HashSet::<String>::new();

    // Frames draw promptly on discrete user input / mode changes / idle wakeups
    // (`urgent_draw`), and pace continuous streaming/mouse bursts to ~60 Hz
    // (`FRAME_INTERVAL`) so burst deltas coalesce into one draw.
    let mut dirty = true;
    let mut urgent_draw = true;
    let mut last_draw = std::time::Instant::now();
    let jank_threshold = may_agent::tui::perf::jank_threshold();

    loop {
        enum Event {
            WorkerBuilt(Box<Result<AgentWorker, may_agent::tui::runtime::TuiRuntimeError>>),
            Agent(TuiEvent),
            ForeignTurn(may_agent::agent::ForeignTurn),
            Context(Option<TuiEvent>),
            Terminal(Box<AppEvent>),
            FrameTick,
        }

        // Once a session worker attaches, its `follow_session_globals` stream
        // carries `session_index`; drop the pre-session `cwd` watcher so the
        // TUI does not open two concurrent `session_index` SSE streams.
        if worker.is_some() {
            pre_session_index = None;
        } else if pre_session_index.is_none()
            && let Some(client) = runtime_deps.daemon()
        {
            pre_session_index = Some(may_agent::tui::remote::spawn_index_coverage(
                client.clone(),
                app.cwd.clone(),
                events.sender(),
            ));
        }

        tracing::trace!("=== LOOP START ===");
        let mut phases = may_agent::tui::perf::LoopPhases::default();

        // Draw when something changed and either the change is urgent or the
        // 16 ms frame pacing window has elapsed.
        if dirty && (urgent_draw || last_draw.elapsed() >= FRAME_INTERVAL) {
            let draw_start = std::time::Instant::now();
            draw_frame(terminal, app)?;
            phases.draw = draw_start.elapsed();
            last_draw = draw_start;
            dirty = false;
            urgent_draw = false;
            tracing::trace!("after draw");
        }

        let mode_before = mem::discriminant(&app.mode);

        // Check for model fetch results (non-blocking)
        if let Some(ref mut rx) = app.model_fetch_rx
            && let Ok(models) = rx.try_recv()
        {
            app.handle_fetched_models(models);
            app.model_fetch_rx = None;
            dirty = true;
            urgent_draw = true;
        }

        // Check for provider catalog results for the model-select popup
        if let Some(ref mut rx) = app.model_select_rx
            && let Ok(models) = rx.try_recv()
        {
            app.merge_model_select_models(models);
            app.model_select_rx = None;
            dirty = true;
            urgent_draw = true;
        }

        // Apply finished file diffs to their tool-call blocks (non-blocking)
        if app.poll_file_diffs() {
            dirty = true;
        }

        // Check for clipboard paste results (non-blocking)
        if let Some(ref mut rx) = app.clipboard_rx {
            match rx.try_recv() {
                Ok(result) => {
                    app.clipboard_rx = None;
                    app.pending_attachment_jobs = app.pending_attachment_jobs.saturating_sub(1);
                    app.enqueue_clipboard_result(result);
                    dirty = true;
                    urgent_draw = true;
                }
                Err(TryRecvError::Closed) => {
                    app.clipboard_rx = None;
                    app.pending_attachment_jobs = app.pending_attachment_jobs.saturating_sub(1);
                    app.enqueue_clipboard_result(Err(may_agent::tui::error::TuiError::Clipboard(
                        may_agent::tui::clipboard::ImageError::Clipboard(
                            "clipboard task closed before sending a result".to_string(),
                        ),
                    )));
                    dirty = true;
                    urgent_draw = true;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        let step_start = std::time::Instant::now();
        while let Some(paste) = app.dequeue_pending_paste() {
            app.handle_pending_paste(paste).await;
            dirty = true;
            urgent_draw = true;
        }
        phases.step("paste_results", step_start.elapsed());

        let step_start = std::time::Instant::now();
        app.open_waiting_permission();
        // A daemon run waits on its prompts in the daemon; they show here
        // from the session's runtime state and are answered over REST.
        if matches!(app.mode, may_agent::tui::AppMode::Chat) {
            if let Some(request) = app.session_runtime.waiting_ask_user.clone()
                && shown_prompts.insert(request.id.clone())
            {
                app.show_blocking_prompt(may_agent::tui::AppMode::AskUser(
                    may_agent::tui::AskUserState::for_blocking_prompt(request),
                ));
            } else if let Some(request) = &app.session_runtime.waiting_workspace
                && shown_prompts.insert(request.id.clone())
            {
                app.show_blocking_prompt(may_agent::tui::AppMode::WorkspaceConfirm(
                    may_agent::tui::state::WorkspaceConfirmState {
                        request_id: request.id.clone(),
                        path: request.path.clone(),
                        reason: request.reason.clone(),
                        request: None,
                    },
                ));
            }
        }
        phases.step("pending_permission", step_start.elapsed());

        app.restore_parked_question();

        // Open questions are listed in the status bar and opened with
        // `/questions` or Ctrl+Left; a fresh question (0 -> N) pops the
        // docked panel itself, notifies, and rings the terminal bell so the
        // dock icon bounces. Later additions only update the count.
        let step_start = std::time::Instant::now();
        if app.reconcile_open_questions() {
            let backend = terminal.backend_mut();
            let _ = backend
                .write_all(b"\x07")
                .and_then(|()| io::Write::flush(backend));
            dirty = true;
            urgent_draw = true;
        }
        if mem::discriminant(&app.mode) != mode_before {
            dirty = true;
            urgent_draw = true;
        }

        phases.step("questions+listeners", step_start.elapsed());

        // A saved change to the cache lifetime or compaction model replaces
        // the idle worker with one built from the saved config.
        if worker.is_some()
            && worker_build.is_none()
            && agent_handle.is_none()
            && app.worker_settings != may_agent::agent::AgentLiveSettings::of(&app.config)
        {
            match runtime_deps.begin_reload_worker(app) {
                Ok(build) => {
                    worker_build = Some(WorkerBuild {
                        purpose: WorkerBuildPurpose::Reconfigure,
                        build,
                    });
                }
                Err(error) => {
                    app.worker_settings = may_agent::agent::AgentLiveSettings::of(&app.config);
                    app.chat
                        .push_error(&format!("Failed to apply the saved settings: {error}"));
                    dirty = true;
                    urgent_draw = true;
                }
            }
        }

        // Check for queued messages - start processing if agent is idle. The
        // run lease is taken before any message leaves the queue.
        if agent_handle.is_none()
            && let Some(w) = worker.as_ref()
        {
            let step_start = std::time::Instant::now();
            match runtime_deps.begin_queued_run(app)? {
                QueuedRunStart::Started(msg) => {
                    busy_elsewhere_notified = false;
                    agent_handle = Some(
                        runtime_deps
                            .start_agent_task(app, w, msg, &mut pending_title_gen)
                            .await?,
                    );
                    assistant_response.clear();
                    dirty = true;
                    urgent_draw = true;
                    continue;
                }
                QueuedRunStart::Busy => {
                    if !busy_elsewhere_notified {
                        busy_elsewhere_notified = true;
                        app.set_status(
                            "This session is running elsewhere; the message stays queued",
                        );
                        dirty = true;
                        urgent_draw = true;
                    }
                }
                QueuedRunStart::Nothing => busy_elsewhere_notified = false,
            }
            phases.step("begin_queued_run", step_start.elapsed());
        }

        // If housekeeping opened a modal or applied an urgent background result
        // after our draw, present it immediately before sleeping in select.
        if dirty && urgent_draw {
            continue;
        }

        tracing::trace!("entering select");

        // A queued key/paste/mouse/resize beats a ready agent event: a
        // thinking stream keeps `handle.recv()` ready, and `future::or`
        // would otherwise never take the Terminal branch.
        let event = if let Some(ev) = events.try_recv_input() {
            Some(Event::Terminal(Box::new(ev)))
        } else {
            futures_lite::future::or(
                async {
                    if dirty && !urgent_draw {
                        let remaining = FRAME_INTERVAL.saturating_sub(last_draw.elapsed());
                        async_io::Timer::after(remaining).await;
                        Some(Event::FrameTick)
                    } else {
                        futures_lite::future::pending().await
                    }
                },
                futures_lite::future::or(
                    async {
                        match worker_build.as_mut() {
                            Some(pending) => {
                                Some(Event::WorkerBuilt(Box::new(pending.build.wait().await)))
                            }
                            None => futures_lite::future::pending().await,
                        }
                    },
                    futures_lite::future::or(
                        async {
                            if let Some(ref handle) = agent_handle {
                                let result = handle.recv().await;
                                tracing::trace!("agent handle.recv() RETURNED");
                                result.map(Event::Agent)
                            } else if let Some(worker) = worker.as_ref() {
                                // A turn another client started, rendered
                                // while this TUI has none of its own.
                                worker.next_foreign_turn().await.map(Event::ForeignTurn)
                            } else {
                                futures_lite::future::pending().await
                            }
                        },
                        futures_lite::future::or(
                            async {
                                if let Some(ref handle) = context_handle {
                                    // None means the report channel closed —
                                    // surface it as an event so the handle is
                                    // cleared instead of quitting the loop.
                                    Some(Event::Context(handle.recv().await))
                                } else {
                                    futures_lite::future::pending().await
                                }
                            },
                            async {
                                let result = events.next().await;
                                if !matches!(result, Some(AppEvent::Tick)) {
                                    tracing::trace!(
                                        "events.next() RETURNED: {:?}",
                                        result.as_ref().map(|_| "event")
                                    );
                                }
                                result.map(|event| Event::Terminal(Box::new(event)))
                            },
                        ),
                    ),
                ),
            )
            .await
        };

        tracing::trace!(
            "select completed, event type: {}",
            match &event {
                Some(Event::WorkerBuilt(_)) => "WorkerBuilt",
                Some(Event::Agent(_)) => "Agent",
                Some(Event::ForeignTurn(_)) => "ForeignTurn",
                Some(Event::Context(_)) => "Context",
                Some(Event::Terminal(_)) => "Terminal",
                Some(Event::FrameTick) => "FrameTick",
                None => "None",
            }
        );

        let Some(event) = event else {
            tracing::warn!("All channels closed, exiting");
            agent_left_running = agent_handle.is_some() || app.agent_working();
            break;
        };
        let event_kind = match &event {
            Event::Terminal(e) => e.kind(),
            Event::WorkerBuilt(_) => "worker_built",
            Event::Agent(_) => "agent",
            Event::ForeignTurn(_) => "foreign_turn",
            Event::Context(_) => "context",
            Event::FrameTick => "frame_tick",
        };

        match event {
            Event::FrameTick => {
                // Frame pacing deadline elapsed; guarantee the next top-of-loop draws.
                urgent_draw = true;
            }

            Event::WorkerBuilt(built) => {
                let finished = worker_build
                    .take()
                    .expect("a built worker comes from the pending worker build");
                finish_worker_build(app, worker, finished, *built).await?;
                if let Some(w) = worker.as_ref()
                    && let Some(turn) = held_turn.as_mut().and_then(|held| held.turn.take())
                {
                    agent_handle = Some(w.send(turn));
                    assistant_response.clear();
                }
                dirty = true;
                urgent_draw = true;
            }

            Event::ForeignTurn(turn) => {
                // After a reload the turn's own message is already in the
                // history: it is not shown a second time.
                let stored = turn.message_id.is_some_and(|id| {
                    app.session_manager
                        .current()
                        .is_some_and(|session| session.holds_message(id))
                });
                let content = turn.content.filter(|_| !stored);
                let message = may_agent::tui::queue::PendingMessage {
                    id: None,
                    content: content.clone().unwrap_or_default(),
                    hidden_context_xml: None,
                    attachments: Vec::new(),
                    queued_at: jiff::Timestamp::now(),
                    delivery_mode: may_agent::session::PendingUserMessageMode::Queue,
                    display: content.is_none().then(String::new),
                };
                if let Some(content) = content {
                    app.session_manager
                        .record_unpersisted(may_agent::session::ChatMessage::user(content));
                }
                app.start_processing(&message);
                app.set_turn_started_at(turn.started_at);
                assistant_response.clear();
                agent_handle = Some(turn.handle);
                dirty = true;
                urgent_draw = true;
            }

            Event::Agent(first_tui_event) => {
                let batch_start = std::time::Instant::now();
                let mut current = Some(first_tui_event);
                let mut drained = 0usize;
                while let Some(tui_event) = current.take() {
                    drained += 1;
                    dirty = true;
                    urgent_draw |= is_urgent_agent_event(&tui_event);
                    // The handed-over turn has started in the daemon: what was
                    // sent behind it now queues after it.
                    if let Some(held) = held_turn.take_if(|held| held.turn.is_none()) {
                        for message in &held.behind {
                            let posted = runtime_deps.post_enqueue(app, message).await;
                            app.settle(posted);
                        }
                    }
                    match tui_event {
                        TuiEvent::Stage(stage) => {
                            app.activity_phase =
                                may_agent::tui::ui::chat::ActivityPhase::Stage(stage);
                        }
                        TuiEvent::Agent(result) => {
                            // The wait that followed a failure is over.
                            app.clear_persistent_status();
                            // Capture text for title generation
                            if let Ok(TimedEvent {
                                at,
                                event:
                                    AgentEvent::BlockDelta {
                                        kind: OutputKind::Text,
                                        ref text,
                                        ..
                                    },
                                ref agent,
                                ..
                            }) = result
                                && agent.is_main()
                            {
                                let at =
                                    jiff::Timestamp::new(at.as_second(), at.subsec_nanosecond())
                                        .expect("valid timestamp");
                                assistant_response.push(text, at);
                            }
                            let ended = app.handle_agent_event(result);
                            if ended {
                                runtime_deps.finish_agent_task(
                                    app,
                                    &mut agent_handle,
                                    &mut pending_title_gen,
                                    &assistant_response,
                                    TurnEnd::Finished,
                                );
                            }
                        }
                        TuiEvent::ContextReport(_)
                        | TuiEvent::UsageReport(_)
                        | TuiEvent::ContextDump(_)
                        | TuiEvent::SideRequest(_)
                        | TuiEvent::SideModel(_)
                        | TuiEvent::ContextDumpSaved { .. } => {
                            // Reports arrive on the context channel; the agent
                            // channel only carries them if the channels raced.
                        }
                        TuiEvent::ReasoningEnd { seconds } => {
                            app.finish_thinking(seconds);
                        }
                        TuiEvent::ToolReading { call_id, reading } => {
                            app.chat.set_tool_reading(&call_id, reading);
                        }
                        TuiEvent::ToolCard { call_id, card } => {
                            app.chat.set_tool_card(&call_id, card);
                        }
                        TuiEvent::ToolEnd { call_id, refused } => {
                            if refused {
                                app.chat.set_tool_refused(&call_id);
                            }
                        }
                        TuiEvent::Hold { reason, .. } => match reason {
                            HoldReason::Retry { until, retry } => {
                                let at = until
                                    .to_zoned_datetime(jiff::tz::TimeZone::system())
                                    .strftime("%H:%M:%S")
                                    .to_string();
                                app.set_persistent_status(format!(
                                    "Provider error — retrying ({retry}) at {at} · esc to cancel"
                                ));
                            }
                            HoldReason::Quota { until } => {
                                let at = until
                                    .to_zoned_datetime(jiff::tz::TimeZone::system())
                                    .strftime("%b %d, %Y %H:%M %Z")
                                    .to_string();
                                app.chat.push_notice(&format!(
                                    "Usage limit reached — continuing automatically at {at}"
                                ));
                                app.set_persistent_status(format!(
                                    "Usage limit — continuing automatically at {at} · esc to cancel"
                                ));
                            }
                            HoldReason::Network => {
                                app.set_persistent_status(
                                    "Waiting for the network — continuing automatically · esc to cancel"
                                        .to_string(),
                                );
                            }
                        },
                        TuiEvent::Retract => {
                            app.retract_response();
                            assistant_response.clear();
                        }
                        TuiEvent::ReplyTranslated { text, language } => {
                            app.chat.set_translation(text, &language);
                        }
                        TuiEvent::Withdrawn { content, own } => {
                            assistant_response.clear();
                            app.withdraw_turn(content, own);
                        }
                        TuiEvent::Compacted(result) => match result {
                            Ok(Some(stats)) => {
                                app.set_status(format!(
                                    "Compacted {} messages",
                                    stats.messages_compacted
                                ));
                            }
                            Ok(None) => {
                                app.set_status("Nothing to compact");
                            }
                            Err(err) => {
                                app.chat.push_error(&format!("Compaction failed: {err}"));
                            }
                        },
                        TuiEvent::Complete => {
                            runtime_deps.finish_agent_task(
                                app,
                                &mut agent_handle,
                                &mut pending_title_gen,
                                &assistant_response,
                                TurnEnd::Finished,
                            );
                        }
                        TuiEvent::LoopStopped(message) => {
                            app.chat.push_notice(&message);
                            runtime_deps.finish_agent_task(
                                app,
                                &mut agent_handle,
                                &mut pending_title_gen,
                                &assistant_response,
                                TurnEnd::Finished,
                            );
                        }
                        TuiEvent::Error(err) => {
                            app.chat.push_error(&err);
                            runtime_deps.finish_agent_task(
                                app,
                                &mut agent_handle,
                                &mut pending_title_gen,
                                &assistant_response,
                                TurnEnd::Finished,
                            );
                        }
                    }
                    if drained >= MAX_AGENT_DRAIN
                        || batch_start.elapsed() >= AGENT_DRAIN_BUDGET
                        || events.backlog() > 0
                    {
                        break;
                    }
                    current = agent_handle.as_ref().and_then(AgentHandle::try_recv);
                }
                phases.event = batch_start.elapsed();
            }

            Event::Context(event) => {
                dirty = true;
                urgent_draw = true;
                context_handle = None;
                match event {
                    Some(TuiEvent::ContextReport(Ok(report))) => {
                        app.chat.push_context_report(report);
                        app.scroll = usize::MAX;
                    }
                    Some(TuiEvent::ContextReport(Err(err))) => {
                        app.chat
                            .push_error(&format!("Context report failed: {err}"));
                    }
                    Some(TuiEvent::UsageReport(report)) => {
                        app.chat.push_usage_report(report);
                        app.scroll = usize::MAX;
                    }
                    Some(TuiEvent::ContextDump(Ok(dump))) => {
                        let message_count = dump.messages.len();
                        let text = dump.render();
                        let dir = app.session_manager.current().map(|session| {
                            may_agent::session::SessionPaths::new(session.sandbox_dir.clone())
                                .outputs_dir()
                        });
                        match dir {
                            Some(dir) => {
                                let path = dir.join("context-dump.md");
                                let write = match async_fs::create_dir_all(&dir).await {
                                    Ok(()) => async_fs::write(&path, &text).await,
                                    Err(error) => Err(error),
                                };
                                match write {
                                    Ok(()) => {
                                        app.chat.push_notice(&format!(
                                            "Context dump written to {} — {message_count} messages",
                                            path.display(),
                                        ));
                                        app.scroll = usize::MAX;
                                    }
                                    Err(error) => {
                                        app.chat
                                            .push_error(&format!("Context dump failed: {error}"));
                                    }
                                }
                            }
                            None => app.chat.push_error("No active session for context dump"),
                        }
                    }
                    Some(TuiEvent::ContextDump(Err(err))) => {
                        app.chat.push_error(&format!("Context dump failed: {err}"));
                    }
                    Some(TuiEvent::ContextDumpSaved {
                        path,
                        message_count,
                    }) => {
                        app.chat.push_notice(&format!(
                            "Context dump written to {path} — {message_count} messages"
                        ));
                        app.scroll = usize::MAX;
                    }
                    Some(TuiEvent::Error(err)) => app.chat.push_error(&err),
                    _ => {}
                }
            }

            Event::Terminal(first_terminal_event) => {
                let ev_start = std::time::Instant::now();
                let mut raw_batch = Vec::with_capacity(16);
                raw_batch.push(*first_terminal_event);
                events.drain_ready(&mut raw_batch, MAX_TERMINAL_DRAIN);
                let batch = may_agent::tui::event::coalesce_events(raw_batch);
                let mut should_quit = false;

                for terminal_event in batch {
                    match &terminal_event {
                        AppEvent::Tick => {
                            let hover_modifier_changed = app.refresh_host_open_modifiers();
                            let tick_redraw = hover_modifier_changed
                                || app.processing
                                || app.index_loading
                                || app.new_year.animating()
                                || app.compaction.is_holding()
                                || (matches!(app.mode, may_agent::tui::AppMode::SessionSelect)
                                    && app.session_list.iter().any(|session| session.working))
                                || last_draw.elapsed() >= std::time::Duration::from_secs(1);
                            if tick_redraw {
                                dirty = true;
                            }
                        }
                        AppEvent::Mouse(mouse)
                            if matches!(
                                mouse.kind,
                                MouseEventKind::Moved
                                    | MouseEventKind::Drag(_)
                                    | MouseEventKind::ScrollUp
                                    | MouseEventKind::ScrollDown
                            ) =>
                        {
                            dirty = true;
                        }
                        AppEvent::MouseScroll { .. }
                        | AppEvent::TerminalOutputs(_)
                        | AppEvent::PipelineStageOutputs(_) => {
                            dirty = true;
                        }
                        _ => {
                            dirty = true;
                            urgent_draw = true;
                        }
                    }

                    // Interrupt only from plain chat mode — while a popup or
                    // dialog is open, Esc/Ctrl+C belong to that view's own
                    // handler (Esc closes it instead of aborting the agent).
                    if agent_handle.is_some()
                        && matches!(app.mode, may_agent::tui::AppMode::Chat)
                        && let AppEvent::Key(key_code, modifiers) = &terminal_event
                    {
                        let is_ctrl_c = *key_code == KeyCode::Char('c')
                            && modifiers.contains(KeyModifiers::CONTROL);
                        let is_esc = *key_code == KeyCode::Esc;
                        // Esc while a subagent runs stops just that run; a second
                        // Esc (or Ctrl+C) still aborts the whole turn.
                        if is_esc && app.cancel_all_subagents() {
                            dirty = true;
                            urgent_draw = true;
                            continue;
                        }
                        if is_ctrl_c || is_esc {
                            tracing::info!("Agent interrupted by user");
                            app.last_esc_at = Some(std::time::Instant::now());
                            if let Some(handle) = agent_handle.take() {
                                handle.cancel();
                            }
                            app.status = None;
                            app.flush_pending_reasoning();
                            app.chat.interrupt_turn();
                            runtime_deps.finish_agent_task(
                                app,
                                &mut agent_handle,
                                &mut pending_title_gen,
                                &assistant_response,
                                TurnEnd::Interrupted,
                            );
                            dirty = true;
                            urgent_draw = true;
                            continue;
                        }
                    }

                    if let AppEvent::SessionDeleted {
                        deleted: Some(session_id),
                        ..
                    } = &terminal_event
                    {
                        runtime_deps.evict_session(session_id);
                    }

                    // The handler boundary: a failed request or session operation
                    // while handling this event is reported in the chat by
                    // `App::settle`; it never leaves the loop.
                    let dispatched = async {
                    match app.handle_event(terminal_event)? {
                    Some(SendAction::Quit) => {
                        agent_left_running = agent_handle.is_some() || app.agent_working();
                        return Ok(LoopFlow::Quit);
                    }
                    Some(SendAction::Relaunch) => {
                        relaunching = true;
                        return Ok(LoopFlow::Quit);
                    }
                    Some(SendAction::StopAgentAndQuit) => {
                        if let (Some(client), Some(session)) =
                            (runtime_deps.daemon(), app.session_manager.current())
                        {
                            let stopped: Result<serde_json::Value, _> = client
                                .delete(&may_agent::client::session_path(
                                    session.id.as_str(),
                                    "/turns/current",
                                ))
                                .await;
                            if let Err(error) = stopped {
                                tracing::warn!(%error, "failed to stop the session's run before quitting");
                            }
                        } else if let Some(handle) = agent_handle.take() {
                            handle.cancel();
                        }
                        return Ok(LoopFlow::Quit);
                    }
                    Some(SendAction::NewSession) => {
                        held_turn = None;
                        runtime_deps.begin_new_session(app, worker).await?;
                    }
                    Some(SendAction::NewCloudSession(machine_type)) => {
                        held_turn = None;
                        // The session works on its codespace, never in this
                        // directory, so no launch trust gates it.
                        runtime_deps.begin_new_session(app, worker).await?;
                        app.session_manager.run_in_cloud(machine_type.clone())?;
                        app.set_status(format!(
                            "New cloud session on {machine_type}: its codespace is created with the first message"
                        ));
                    }
                    Some(SendAction::LoadSession(id)) => {
                        held_turn = None;
                        worker_build = Some(WorkerBuild {
                            purpose: WorkerBuildPurpose::Session,
                            build: runtime_deps.begin_load_session(app, worker, &id).await?,
                        });
                    }
                    Some(SendAction::RulesImport(source)) => {
                        match runtime_deps.begin_rules_import(app, worker, source).await {
                            Ok(Some(build)) => {
                                held_turn = None;
                                worker_build = Some(WorkerBuild {
                                    purpose: WorkerBuildPurpose::Session,
                                    build,
                                });
                            }
                            Ok(None) => {}
                            Err(error) => {
                                app.chat.push_error(&format!("{error}"));
                            }
                        }
                    }
                    Some(SendAction::ResumeImport { source, query }) => {
                        match runtime_deps
                            .begin_import_session(app, worker, source, &query)
                            .await
                        {
                            Ok(build) => {
                                worker_build = Some(WorkerBuild {
                                    purpose: WorkerBuildPurpose::Session,
                                    build,
                                });
                            }
                            Err(error) => {
                                app.chat.push_error(&format!("{error}"));
                            }
                        }
                    }
                    Some(SendAction::Rewind {
                        history_index,
                        restore_code,
                    }) => {
                        if agent_handle.is_none() {
                            match runtime_deps
                                .rewind_conversation(app, worker, history_index, restore_code)
                                .await
                            {
                                Ok(build) => {
                                    worker_build = Some(WorkerBuild {
                                        purpose: WorkerBuildPurpose::Session,
                                        build,
                                    });
                                }
                                Err(error) => {
                                    app.chat.push_error(&format!("Rewind failed: {error}"));
                                }
                            }
                        } else {
                            app.chat.push_notice(
                                "Wait for the current turn to finish before rewinding",
                            );
                        }
                    }
                    Some(SendAction::Send(msg)) => {
                        // A not-yet-persisted session reaches the daemon on
                        // this first send; the turn it starts arrives on the
                        // worker's event stream as a foreign turn.
                        if let Some(build) = runtime_deps.materialize_session(app).await? {
                            worker_build = Some(WorkerBuild {
                                purpose: WorkerBuildPurpose::Session,
                                build,
                            });
                        }
                        if agent_handle.is_none() && worker.is_none() && worker_build.is_some() {
                            // The worker is still being built: show the turn
                            // now and send it as soon as the worker exists.
                            let turn =
                                RuntimeDeps::show_agent_turn(app, msg, &mut pending_title_gen)
                                    .await?;
                            held_turn = Some(HeldTurn {
                                turn: Some(turn),
                                behind: Vec::new(),
                            });
                        } else if agent_handle.is_none()
                            && let Some(w) = worker.as_ref()
                        {
                            if runtime_deps.begin_run(app)? {
                                agent_handle = Some(runtime_deps.start_agent_task(
                                    app,
                                    w,
                                    msg,
                                    &mut pending_title_gen,
                                ).await?);
                                assistant_response.clear();
                            } else {
                                app.chat.push_notice(
                                    "This session is running elsewhere; the message stays queued",
                                );
                                runtime_deps.enqueue_pending_message(app, msg).await?;
                            }
                        } else {
                            // A turn is in flight, or the session's worker is
                            // still being prepared; the message waits on the
                            // session queue, exactly like an enqueued one.
                            runtime_deps.enqueue_pending_message(app, msg).await?;
                        }
                    }
                    Some(SendAction::EnqueuePending(msg)) => {
                        if let Some(build) = runtime_deps.materialize_session(app).await? {
                            worker_build = Some(WorkerBuild {
                                purpose: WorkerBuildPurpose::Session,
                                build,
                            });
                        }
                        if let Some(held) = held_turn.as_mut() {
                            app.queue.enqueue(msg.clone());
                            held.behind.push(msg);
                        } else {
                            runtime_deps.enqueue_pending_message(app, msg).await?;
                        }
                    }
                    Some(SendAction::WithdrawSteer(steer)) => {
                        let withdrew_local = held_turn.as_mut().and_then(|held| {
                            held.behind
                                .iter()
                                .rposition(|msg| {
                                    msg.delivery_mode
                                        == may_agent::session::PendingUserMessageMode::Steer
                                        && msg.content == steer.content
                                })
                                .map(|idx| held.behind.remove(idx))
                        });
                        if let Some(local) = withdrew_local {
                            let _ = app.queue.take_pending_steer();
                            app.restore_withdrawn_steer(local);
                        } else {
                            runtime_deps.withdraw_pending_steer(app, steer).await?;
                        }
                    }
                    Some(SendAction::RespondAskUser {
                        request_id,
                        request,
                        blocking,
                        answers,
                    }) => {
                        if blocking {
                            let session_id = app
                                .session_manager
                                .current()
                                .map(|session| session.id.clone())
                                .ok_or_else(|| anyhow::anyhow!("No active session"))?;
                            match runtime_deps
                                .resolve_ask_user_response(&session_id, &request_id, &answers)
                                .await
                            {
                                Ok(ResponseCommit::Committed) => {
                                    if let Some(request) = request {
                                        request.respond(answers).unwrap_or_else(|_| {
                                            panic!(
                                                "{}",
                                                may_agent::tui::app::ERR_TOOL_RESPONSE_SEND.trim()
                                            )
                                        });
                                    }
                                }
                                Ok(ResponseCommit::Lost(committed)) => {
                                    if let Some(request) = request {
                                        request.respond(committed).unwrap_or_else(|_| {
                                            panic!(
                                                "{}",
                                                may_agent::tui::app::ERR_TOOL_RESPONSE_SEND.trim()
                                            )
                                        });
                                    }
                                    app.chat.push_notice(
                                        "That prompt was already answered elsewhere; the run continues with that answer, not yours",
                                    );
                                }
                                Ok(ResponseCommit::Withdrawn) => app.chat.push_notice(
                                    "That prompt was withdrawn; your answer was not sent",
                                ),
                                Err(error) => {
                                    if request.is_none()
                                        && let Some(waiting) = app
                                            .session_runtime
                                            .waiting_ask_user
                                            .as_ref()
                                            .filter(|waiting| waiting.id == request_id)
                                            .cloned()
                                    {
                                        app.chat.push_notice(&format!(
                                            "Your answer was not sent and the prompt is still waiting: {error}"
                                        ));
                                        app.mode = may_agent::tui::AppMode::AskUser(
                                            may_agent::tui::AskUserState::for_blocking_prompt(
                                                waiting,
                                            ),
                                        );
                                    } else {
                                        return Err(error.into());
                                    }
                                }
                            }
                        } else {
                            match runtime_deps
                                .answer_open_question(&request_id, &answers)
                                .await
                            {
                                Ok(true) => {}
                                Ok(false) => app.chat.push_notice(
                                    "That question is no longer open; your answer was not sent",
                                ),
                                Err(error) => {
                                    app.chat.push_notice(&format!(
                                        "Your answer was not sent and the question is still open: {error}"
                                    ));
                                    if let Some(open) = app
                                        .session_runtime
                                        .open_questions
                                        .iter()
                                        .find(|open| open.id == request_id)
                                        .cloned()
                                    {
                                        app.mode = may_agent::tui::AppMode::AskUser(
                                            may_agent::tui::AskUserState::for_open_question(open),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Some(SendAction::ReloadHistory) => {
                        app.spawn_reload_chat();
                    }
                    Some(SendAction::DesktopNotification(notification)) => {
                        // The terminal write stays off the event loop; a
                        // failure never reaches the popup.
                        let protocol = may_agent::tui::desktop_notification::Protocol::detect(
                            std::env::var("TERM_PROGRAM").ok().as_deref(),
                            std::env::var("TERM").ok().as_deref(),
                        );
                        blocking::unblock(move || {
                            if let Err(error) = may_agent::tui::desktop_notification::raise(
                                &notification,
                                protocol,
                            ) {
                                tracing::warn!(%error, "failed to raise the desktop notification");
                            }
                        })
                        .detach();
                    }
                    Some(SendAction::OpenQuestions) => {
                        let open = app.session_runtime.open_questions.clone();
                        if open.is_empty() {
                            app.chat.push_notice("No open questions");
                        } else {
                            let index = app.question_cursor % open.len();
                            app.question_cursor = index + 1;
                            let request = open
                                .into_iter()
                                .nth(index)
                                .expect("the index is within the open questions");
                            app.mode = may_agent::tui::AppMode::AskUser(
                                may_agent::tui::AskUserState::for_open_question(request),
                            );
                        }
                    }
                    Some(SendAction::StartCopilotAuth) => {
                        run_copilot_auth(app, events, terminal).await?;
                    }
                    Some(SendAction::StartChatgptAuth) => {
                        run_chatgpt_auth(app, events, terminal).await?;
                    }
                    Some(SendAction::StartGrokAuth) => {
                        run_grok_auth(app, events, terminal).await?;
                    }
                    Some(SendAction::StartOpenrouterAuth) => {
                        run_openrouter_auth(app, events, terminal).await?;
                    }
                    Some(SendAction::StartQuotioAuth) => {
                        run_quotio_auth(app, events, terminal).await?;
                    }
                    Some(SendAction::ForgeToken { host, token }) => {
                        run_forge_configure(
                            app,
                            may_agent::daemon::forge_auth::ConfigureForgeAuthRequest {
                                host,
                                kind: None,
                                mode: may_agent::forge::ForgeAuthMode::Token,
                                client_id: None,
                                token: Some(token),
                            },
                        )
                        .await?;
                    }
                    Some(SendAction::ForgeCli { host }) => {
                        run_forge_configure(
                            app,
                            may_agent::daemon::forge_auth::ConfigureForgeAuthRequest {
                                host,
                                kind: None,
                                mode: may_agent::forge::ForgeAuthMode::Cli,
                                client_id: None,
                                token: None,
                            },
                        )
                        .await?;
                    }
                    Some(SendAction::ForgeOauth { host, client_id }) => {
                        run_forge_oauth(app, events, terminal, host, client_id).await?;
                    }
                    Some(SendAction::ForgeLogout { host }) => {
                        run_forge_logout(app, host).await?;
                    }
                    Some(SendAction::SwitchModel(model)) => {
                        let persisted = app
                            .session_manager
                            .current()
                            .is_some_and(|session| session.persisted);
                        if persisted {
                            match runtime_deps.begin_switch_model(app, &model) {
                                Ok(build) => {
                                    worker_build = Some(WorkerBuild {
                                        purpose: WorkerBuildPurpose::SwitchModel,
                                        build,
                                    });
                                }
                                Err(e) => {
                                    app.chat.push_error(&format!("Failed to switch model: {e}"));
                                }
                            }
                        } else {
                            // Ephemeral session: keep the pick in memory; the
                            // materializing build resolves it.
                            if let Some(session) = app.session_manager.current_mut() {
                                session.model = Some(model.clone());
                            }
                            app.set_current_model(&model);
                            app.config.last_model = model.parse().ok();
                            if let Err(e) = app.config.clone().save().await {
                                tracing::warn!("Failed to save config: {}", e);
                            }
                        }
                    }
                    Some(SendAction::SetEffort(effort)) => {
                        if !app
                            .session_manager
                            .current()
                            .is_some_and(|session| session.persisted)
                        {
                            // The session does not exist yet; the pick rides
                            // along on the materializing PUT.
                            app.current_effort = effort;
                        } else if let (Some(client), Some(session_id)) = (
                            app.btw_daemon.clone(),
                            app.session_manager.current().map(|s| s.id.clone()),
                        ) {
                            let tx = app.event_tx.clone();
                            spawn(async move {
                                let result = client
                                    .patch::<_, serde_json::Value>(
                                        &format!("/api/sessions/{}", session_id.as_str()),
                                        &serde_json::json!({"reasoningEffort": effort}),
                                    )
                                    .await
                                    .map(|_| effort)
                                    .map_err(may_agent::tui::error::TuiError::from);
                                let _ = tx.send(AppEvent::EffortApplied(result)).await;
                            })
                            .detach();
                        }
                    }
                    Some(SendAction::SetTrumanEffort(effort)) => {
                        match may_agent::model_selector::parse_reasoning_effort(&effort) {
                            None => app
                                .chat
                                .push_error(&format!("Unknown Truman effort '{effort}'")),
                            Some(parsed) => {
                                if let Some(mut truman) = app.session_runtime.truman.clone() {
                                    let session_id = app
                                        .session_manager
                                        .current()
                                        .map(|session| session.id.clone());
                                    if let (Some(client), Some(session_id)) =
                                        (runtime_deps.daemon(), session_id)
                                    {
                                        truman.effort = Some(parsed);
                                        let patch = client
                                            .patch::<_, serde_json::Value>(
                                                &format!("/api/sessions/{session_id}"),
                                                &serde_json::json!({
                                                    "truman": truman,
                                                    "rememberTrumanEffort": true,
                                                }),
                                            )
                                            .await;
                                        match patch {
                                            Ok(_) => {
                                                if let Some(current) =
                                                    app.session_runtime.truman.as_mut()
                                                {
                                                    current.effort = Some(parsed);
                                                }
                                                app.config.experimental.truman_effort =
                                                    Some(parsed);
                                                app.chat.push_notice(&format!(
                                                    "Truman effort set to {effort}"
                                                ));
                                            }
                                            Err(error) => {
                                                app.chat.push_error(&error.to_string());
                                            }
                                        }
                                    } else {
                                        app.chat.push_error(
                                            "Cannot set Truman effort while the daemon is unavailable",
                                        );
                                    }
                                } else if let Some(client) = runtime_deps.daemon() {
                                    let saved = client
                                        .post::<_, serde_json::Value>(
                                            "/api/config/truman-effort",
                                            &serde_json::json!({ "effort": effort.as_str() }),
                                        )
                                        .await;
                                    match saved {
                                        Ok(_) => {
                                            app.config.experimental.truman_effort = Some(parsed);
                                            app.chat.push_notice(&format!(
                                                "Default Truman effort set to {effort}"
                                            ));
                                        }
                                        Err(error) => app.chat.push_error(&error.to_string()),
                                    }
                                } else {
                                    app.config.experimental.truman_effort = Some(parsed);
                                    if let Err(error) = app.config.clone().save().await {
                                        tracing::warn!("Failed to save config: {}", error);
                                    }
                                    app.chat.push_notice(&format!(
                                        "Default Truman effort set to {effort}"
                                    ));
                                }
                            }
                        }
                    }
                    Some(
                        SendAction::OpenChatgptAuthUrl { url, code }
                        | SendAction::OpenCopilotAuthUrl { url, code }
                        | SendAction::OpenGrokAuthUrl { url, code },
                    ) => {
                        open_url_in_background(url, Some(code));
                    }
                    Some(SendAction::OpenOpenrouterAuthUrl { url }) => {
                        open_url_in_background(url, None);
                    }
                    Some(SendAction::BugReport) => {
                        spawn_bug_snapshot(app, log_ring.clone(), events.sender());
                    }
                    Some(SendAction::ToggleOrchestrator) => {
                        let session_id = app
                            .session_manager
                            .current()
                            .map(|session| session.id.clone());
                        match (runtime_deps.daemon(), session_id) {
                            (Some(client), Some(session_id)) => {
                                let next = if app.session_runtime.execution_mode.is_orchestrator() {
                                    may_agent::session::ExecutionMode::Standard
                                } else {
                                    may_agent::session::ExecutionMode::Orchestrator
                                };
                                let put = client
                                    .patch::<_, serde_json::Value>(
                                        &format!("/api/sessions/{session_id}"),
                                        &serde_json::json!({ "executionMode": next }),
                                    )
                                    .await;
                                match put {
                                    Ok(_) => app.chat.push_notice(if next.is_orchestrator() {
                                        "Orchestrator mode on: hands-on work delegates to subagents"
                                    } else {
                                        "Orchestrator mode off: back to standard execution"
                                    }),
                                    Err(error) => app.chat.push_error(&error.to_string()),
                                }
                            }
                            _ => app.chat.push_notice("No session is attached"),
                        }
                    }
                    Some(SendAction::ToggleFusion(arg)) => {
                        let session_id = app
                            .session_manager
                            .current()
                            .map(|session| session.id.clone());
                        match (runtime_deps.daemon(), session_id) {
                            (Some(client), Some(session_id)) => {
                                let next_result: Result<may_agent::session::ExecutionMode, String> =
                                    match arg.as_deref().map(str::trim) {
                                        Some("off" | "standard") => {
                                            Ok(may_agent::session::ExecutionMode::Standard)
                                        }
                                        Some(raw) => raw
                                            .parse::<may_agent::model_selector::ModelSelector>()
                                            .map(|sidekick_model| {
                                                may_agent::session::ExecutionMode::Fusion {
                                                    sidekick_model,
                                                }
                                            })
                                            .map_err(|error| {
                                                format!(
                                                    "Invalid sidekick model '{raw}': {error} (expected provider::model)"
                                                )
                                            }),
                                        None if app.session_runtime.execution_mode.is_fusion() => {
                                            Ok(may_agent::session::ExecutionMode::Standard)
                                        }
                                        None => app
                                            .config
                                            .experimental
                                            .fusion_sidekick_model
                                            .clone()
                                            .map(|sidekick_model| {
                                                may_agent::session::ExecutionMode::Fusion {
                                                    sidekick_model,
                                                }
                                            })
                                            .ok_or_else(|| {
                                                "Pass /fusion <provider::model> or set [experimental] fusion_sidekick_model in config.toml".to_string()
                                            }),
                                    };
                                match next_result {
                                    Ok(next) => {
                                        let put = client
                                            .patch::<_, serde_json::Value>(
                                                &format!("/api/sessions/{session_id}"),
                                                &serde_json::json!({ "executionMode": next }),
                                            )
                                            .await;
                                        match put {
                                            Ok(_) => match &next {
                                                may_agent::session::ExecutionMode::Fusion {
                                                    sidekick_model,
                                                } => app.chat.push_notice(&format!(
                                                    "Fusion mode on: persistent sidekick on {sidekick_model}"
                                                )),
                                                _ => app.chat.push_notice(
                                                    "Fusion mode off: back to standard execution",
                                                ),
                                            },
                                            Err(error) => app.chat.push_error(&error.to_string()),
                                        }
                                    }
                                    Err(message) => app.chat.push_error(&message),
                                }
                            }
                            _ => app.chat.push_notice("No session is attached"),
                        }
                    }
                    Some(SendAction::ConfigureTrumanModel {
                        model,
                        pending_prompt,
                    }) => {
                        if let Some(client) = runtime_deps.daemon().cloned() {
                            match model.parse::<may_agent::model_selector::ModelSelector>() {
                                Err(error) => app
                                    .chat
                                    .push_error(&format!("Invalid Truman model '{model}': {error}")),
                                Ok(selector) => {
                                    let patch_state =
                                        may_agent::tui::app::truman_model_patch_state(
                                            app.session_runtime.truman.as_ref(),
                                            pending_prompt.as_deref(),
                                            selector.clone(),
                                        );
                                    if let Some(truman) = patch_state {
                                        if pending_prompt.is_some()
                                            && let Some(build) =
                                                runtime_deps.materialize_session(app).await?
                                        {
                                            worker_build = Some(WorkerBuild {
                                                purpose: WorkerBuildPurpose::Session,
                                                build,
                                            });
                                        }
                                        let session_id = app
                                            .session_manager
                                            .current()
                                            .map(|session| session.id.clone());
                                        if let Some(session_id) = session_id {
                                            let activating = pending_prompt.is_some();
                                            let patch = client
                                                .patch::<_, serde_json::Value>(
                                                    &format!("/api/sessions/{session_id}"),
                                                    &serde_json::json!({
                                                        "truman": truman.clone(),
                                                        "rememberTrumanModel": true,
                                                    }),
                                                )
                                                .await;
                                            match patch {
                                                Ok(_) => {
                                                    let prompt = truman.prompt.clone();
                                                    app.config.experimental.truman_model =
                                                        Some(selector);
                                                    app.session_runtime.truman = Some(truman);
                                                    if activating {
                                                        app.chat.push_notice(&format!(
                                                            "Truman mode on (model: {model}): {prompt}"
                                                        ));
                                                    } else {
                                                        app.chat.push_notice(&format!(
                                                            "Truman model set to {model}"
                                                        ));
                                                    }
                                                }
                                                Err(error) => {
                                                    app.chat.push_error(&error.to_string());
                                                }
                                            }
                                        } else {
                                            app.chat.push_notice("No session is attached");
                                        }
                                    } else {
                                        let save = client
                                            .post::<_, serde_json::Value>(
                                                "/api/config/truman-model",
                                                &serde_json::json!({ "model": model }),
                                            )
                                            .await;
                                        match save {
                                            Ok(_) => {
                                                app.config.experimental.truman_model =
                                                    Some(selector);
                                                app.chat.push_notice(&format!(
                                                    "Default Truman model set to {model}"
                                                ));
                                            }
                                            Err(error) => app.chat.push_error(&error.to_string()),
                                        }
                                    }
                                }
                            }
                        } else {
                            app.chat.push_notice("Daemon is not connected");
                        }
                    }
                    Some(SendAction::EnableTruman { prompt, model }) => {
                        if let Some(build) = runtime_deps.materialize_session(app).await? {
                            worker_build = Some(WorkerBuild {
                                purpose: WorkerBuildPurpose::Session,
                                build,
                            });
                        }
                        let session_id = app
                            .session_manager
                            .current()
                            .map(|session| session.id.clone());
                        match (runtime_deps.daemon(), session_id) {
                            (Some(client), Some(session_id)) => {
                                let patch = client
                                    .patch::<_, serde_json::Value>(
                                        &format!("/api/sessions/{session_id}"),
                                        &serde_json::json!({
                                            "truman": {
                                                "prompt": prompt,
                                                "model": model,
                                            }
                                        }),
                                    )
                                    .await;
                                match patch {
                                    Ok(_) => app.chat.push_notice(&format!(
                                        "Truman mode on (model: {model}): {prompt}"
                                    )),
                                    Err(error) => app.chat.push_error(&error.to_string()),
                                }
                            }
                            _ => app.chat.push_notice("No session is attached"),
                        }
                    }
                    Some(SendAction::DisableTruman) => {
                        if let Some(build) = runtime_deps.materialize_session(app).await? {
                            worker_build = Some(WorkerBuild {
                                purpose: WorkerBuildPurpose::Session,
                                build,
                            });
                        }
                        let session_id = app
                            .session_manager
                            .current()
                            .map(|session| session.id.clone());
                        match (runtime_deps.daemon(), session_id) {
                            (Some(client), Some(session_id)) => {
                                let patch = client
                                    .patch::<_, serde_json::Value>(
                                        &format!("/api/sessions/{session_id}"),
                                        &serde_json::json!({ "truman": null }),
                                    )
                                    .await;
                                match patch {
                                    Ok(_) => app.chat.push_notice("Truman mode off"),
                                    Err(error) => app.chat.push_error(&error.to_string()),
                                }
                            }
                            _ => app.chat.push_notice("No session is attached"),
                        }
                    }
                    Some(SendAction::ToggleYolo) => {
                        let session_id = app
                            .session_manager
                            .current()
                            .map(|session| session.id.clone());
                        match (runtime_deps.daemon(), session_id) {
                            (Some(client), Some(session_id)) => {
                                let enable = !app.session_runtime.yolo;
                                let put = client
                                    .patch::<_, serde_json::Value>(
                                        &format!("/api/sessions/{session_id}"),
                                        &serde_json::json!({ "yolo": enable }),
                                    )
                                    .await;
                                match put {
                                    Ok(_) => app.chat.push_notice(if enable {
                                        "Yolo on: every approval request in this session is granted"
                                    } else {
                                        "Yolo off: approval requests ask again"
                                    }),
                                    Err(error) => app.chat.push_error(&error.to_string()),
                                }
                            }
                            _ => app.chat.push_notice("No session is attached"),
                        }
                    }
                    Some(SendAction::MemoryOff) => {
                        let session_id = app
                            .session_manager
                            .current()
                            .map(|session| session.id.clone());
                        match (runtime_deps.daemon(), session_id) {
                            (Some(client), Some(session_id)) => {
                                if app.session_runtime.memory_off {
                                    app.chat.push_notice(
                                        "Memory is already off for the rest of this session",
                                    );
                                } else {
                                    let put = client
                                        .patch::<_, serde_json::Value>(
                                            &format!("/api/sessions/{session_id}"),
                                            &serde_json::json!({ "memoryOff": true }),
                                        )
                                        .await;
                                    match put {
                                        Ok(_) => app.chat.push_notice(
                                            "Memory off for the rest of this session: it will neither read nor save memories",
                                        ),
                                        Err(error) => app.chat.push_error(&error.to_string()),
                                    }
                                }
                            }
                            _ => app.chat.push_notice("No session is attached"),
                        }
                    }
                    Some(action @ (SendAction::Sleep | SendAction::Wake)) => {
                        let session_id = app
                            .session_manager
                            .current()
                            .map(|session| session.id.clone());
                        match (runtime_deps.daemon(), session_id) {
                            (Some(client), Some(session_id)) => {
                                // The `sleep` event updates the screen; the
                                // turn `/sleep` starts follows as any
                                // other client's turn.
                                let posted = if matches!(action, SendAction::Sleep) {
                                    client
                                        .post::<_, serde_json::Value>(
                                            "/api/sleep",
                                            &serde_json::json!({ "sessionId": session_id.as_str() }),
                                        )
                                        .await
                                } else {
                                    client.delete::<serde_json::Value>("/api/sleep").await
                                };
                                if let Err(error) = posted {
                                    app.chat.push_error(&error.to_string());
                                }
                            }
                            _ => app.chat.push_notice("No session is attached"),
                        }
                    }
                    Some(SendAction::Recap) => {
                        let session_id = app
                            .session_manager
                            .current()
                            .map(|session| session.id.clone());
                        match (runtime_deps.daemon(), session_id) {
                            (Some(client), Some(session_id)) => {
                                app.set_status("Summarizing the session…");
                                let posted = client
                                    .post::<_, serde_json::Value>(
                                        &may_agent::client::session_path(
                                            session_id.as_str(),
                                            "/actions/recap",
                                        ),
                                        &serde_json::json!({}),
                                    )
                                    .await;
                                match posted {
                                    Ok(response) => {
                                        if response["started"] == false {
                                            app.set_status("");
                                            app.chat.push_notice(
                                                "This session is empty — nothing to recap",
                                            );
                                        }
                                    }
                                    // A running turn holds the session: the
                                    // daemon's reason is the answer.
                                    Err(may_agent::client::DaemonClientError::Status {
                                        status,
                                        message,
                                        ..
                                    }) if status == hyper::StatusCode::CONFLICT => {
                                        app.set_status("");
                                        app.chat.push_notice(&message);
                                    }
                                    Err(error) => app.chat.push_error(&error.to_string()),
                                }
                            }
                            _ => app
                                .chat
                                .push_notice("No session is attached — nothing to recap"),
                        }
                    }
                    Some(SendAction::Compact(focus)) => {
                        if agent_handle.is_none() {
                            if let Some(w) = worker.as_ref() {
                                app.processing = true;
                                app.set_status("Compacting conversation...");
                                agent_handle = Some(w.compact(focus));
                            }
                        } else {
                            app.chat.push_error(ERR_WORKER_BUSY.trim());
                        }
                    }
                    Some(SendAction::ContextReport) => {
                        if let Some(w) = worker.as_ref() {
                            if context_handle.is_none() {
                                context_handle = Some(w.context_report());
                            }
                        } else {
                            app.chat
                                .push_notice("Agent is still starting — try again in a moment");
                        }
                    }
                    Some(SendAction::UsageReport) => {
                        if let Some(w) = worker.as_ref() {
                            if context_handle.is_none() {
                                context_handle = Some(w.usage_report());
                            }
                        } else {
                            // The report folds the daemon's request log — no
                            // agent is needed, so a session without a running
                            // worker still answers.
                            let session = app.session_manager.current().map(|session| {
                                (session.id.clone(), session.persisted, session.created_at)
                            });
                            match (runtime_deps.daemon(), session) {
                                (Some(client), Some((session_id, true, _))) => {
                                    match client
                                        .get::<may_agent::agent::SessionUsageReport>(
                                            &may_agent::client::session_path(
                                                session_id.as_str(),
                                                "/usage",
                                            ),
                                        )
                                        .await
                                    {
                                        Ok(report) => {
                                            app.chat.push_usage_report(report);
                                            app.scroll = usize::MAX;
                                        }
                                        Err(error) => {
                                            app.chat.push_error(&error.to_string());
                                        }
                                    }
                                }
                                (_, Some((session_id, false, created_at))) => {
                                    // An ephemeral session has no requests to
                                    // aggregate; its clock started at creation.
                                    app.chat.push_usage_report(
                                        may_agent::agent::assemble_usage_report(
                                            session_id.as_str(),
                                            &[],
                                            &[],
                                            &may_agent::db::SessionIntervals::default(),
                                            Some(created_at.as_millisecond()),
                                            jiff::Timestamp::now().as_millisecond(),
                                        ),
                                    );
                                    app.scroll = usize::MAX;
                                }
                                _ => app
                                    .chat
                                    .push_notice("Agent is still starting — try again in a moment"),
                            }
                        }
                    }
                    Some(SendAction::ContextDump) => {
                        if let Some(w) = worker.as_ref() {
                            if context_handle.is_none() {
                                context_handle = Some(w.context_dump());
                            }
                        } else {
                            app.chat
                                .push_notice("Agent is still starting — try again in a moment");
                        }
                    }
                    Some(SendAction::McpAdd {
                        name,
                        command,
                        args,
                    }) => {
                        let config = MayMcpServerConfig {
                            command: Some(command),
                            args,
                            url: None,
                            env: std::collections::HashMap::new(),
                        };
                        match mcp_manager
                            .add_server(&DefaultExecutor, &name, config)
                            .await
                        {
                            Ok(()) => {
                                app.set_status(format!("Added MCP server: {name}"));
                                app.mcp_servers = mcp_manager.server_info();
                                tracing::info!("Added MCP server: {}", name);
                            }
                            Err(e) => {
                                let err_msg = format!("Failed to add MCP server: {e}");
                                app.chat.push_error(&err_msg);
                                tracing::error!("{}", err_msg);
                            }
                        }
                    }
                    Some(SendAction::McpRemove { name }) => {
                        match mcp_manager.remove_server(&name).await {
                            Ok(()) => {
                                app.set_status(format!("Removed MCP server: {name}"));
                                app.mcp_servers = mcp_manager.server_info();
                                if app.mcp_selected >= app.mcp_servers.len()
                                    && !app.mcp_servers.is_empty()
                                {
                                    app.mcp_selected = app.mcp_servers.len() - 1;
                                }
                                tracing::info!("Removed MCP server: {}", name);
                            }
                            Err(e) => {
                                let err_msg = format!("Failed to remove MCP server: {e}");
                                app.chat.push_error(&err_msg);
                                tracing::error!("{}", err_msg);
                            }
                        }
                    }
                    Some(SendAction::McpReconnect { name }) => {
                        match mcp_manager.reconnect(&DefaultExecutor, &name).await {
                            Ok(()) => {
                                app.set_status(format!("Reconnected to MCP server: {name}"));
                                app.mcp_servers = mcp_manager.server_info();
                                tracing::info!("Reconnected to MCP server: {}", name);
                            }
                            Err(e) => {
                                let err_msg = format!("Failed to reconnect to MCP server: {e}");
                                app.chat.push_error(&err_msg);
                                app.mcp_servers = mcp_manager.server_info();
                                tracing::error!("{}", err_msg);
                            }
                        }
                    }
                    Some(SendAction::SshAdd { name, target }) => {
                        app.start_ssh_probe(name, target);
                    }
                    Some(SendAction::SshRemove { name }) => {
                        if app.config.remove_ssh_server(&name) {
                            app.prune_ssh_attachment(&name);
                            if let Err(e) = app.config.clone().save().await {
                                let err_msg = format!("Failed to save SSH config: {e}");
                                app.chat.push_error(&err_msg);
                            } else {
                                app.set_status(format!("Removed SSH server: {name}"));
                                if app.ssh_selected >= app.config.ssh_servers.len()
                                    && !app.config.ssh_servers.is_empty()
                                {
                                    app.ssh_selected = app.config.ssh_servers.len() - 1;
                                }
                            }
                        }
                    }
                    Some(SendAction::SshToggleAttachment { name }) => {
                        if let Some((profile_id, updated, attached_now)) =
                            app.toggle_ssh_attachment(&name)
                        {
                            let result = match app.session_manager.daemon_handle() {
                                Ok(client) => {
                                    let body = serde_json::json!({ "serverNames": updated });
                                    client
                                        .put::<_, serde_json::Value>(
                                            &format!("/api/profiles/{profile_id}/remotes"),
                                            &body,
                                        )
                                        .await
                                        .map(|_| ())
                                        .map_err(|error| error.to_string())
                                }
                                Err(error) => Err(error.to_string()),
                            };
                            match result {
                                Ok(()) => {
                                    let verb = if attached_now { "Attached" } else { "Detached" };
                                    app.set_status(format!(
                                        "{verb} SSH server {name} for current profile"
                                    ));
                                }
                                Err(error) => {
                                    let _ = app.toggle_ssh_attachment(&name);
                                    app.chat.push_error(&format!(
                                        "Failed to update profile SSH servers: {error}"
                                    ));
                                }
                            }
                        } else {
                            app.chat.push_error("No active profile selected");
                        }
                    }
                    Some(SendAction::RespondLaunchGrant {
                        dir,
                        config_path,
                        approved,
                    }) => {
                        // Grant or denial, the decision is recorded: a
                        // covered directory is never asked again.
                        let dir_for_io = dir.clone();
                        let result = blocking::unblock(move || {
                            may_agent::workspace::WorkspaceConfig::load(&config_path).and_then(
                                |mut config| {
                                    config.record_workdir(
                                        dir_for_io,
                                        if approved {
                                            may_agent::workspace::Permission::ReadWrite
                                        } else {
                                            may_agent::workspace::Permission::ReadOnly
                                        },
                                        Some("launch directory".to_string()),
                                    );
                                    config.save(&config_path)
                                },
                            )
                        })
                        .await;
                        match result {
                            Ok(()) => {
                                if approved {
                                    app.track_workspace_dir(&dir);
                                }
                            }
                            Err(error) => app.chat.push_error(&format!(
                                "Could not record workspace access for {}: {error}",
                                dir.display()
                            )),
                        }
                    }
                    Some(SendAction::RespondRepoTrust {
                        worktree,
                        kind,
                        config_path,
                        level,
                    }) => {
                        if let Some(level) = level {
                            let worktree_for_io = worktree.clone();
                            let result = blocking::unblock(move || {
                                may_agent::trust::persist(
                                    &config_path,
                                    &worktree_for_io,
                                    Some(&kind),
                                    level,
                                )
                            })
                            .await;
                            match result {
                                Ok(()) => app.chat.push_notice(&format!(
                                    "Repository trust for {} is now {}",
                                    worktree.display(),
                                    level.as_str()
                                )),
                                Err(error) => app.chat.push_error(&format!(
                                    "Could not persist repository trust: {error}"
                                )),
                            }
                        }
                    }
                    Some(SendAction::RespondWorkspace {
                        request_id,
                        request,
                        approved,
                    }) => {
                        let session_id = app
                            .session_manager
                            .current()
                            .map(|session| session.id.clone())
                            .ok_or_else(|| anyhow::anyhow!("No active session"))?;
                        match runtime_deps
                            .resolve_workspace_response(&session_id, &request_id, approved)
                            .await?
                        {
                            ResponseCommit::Committed => {
                                if let Some(request) = request {
                                    request.respond(approved).unwrap_or_else(|_| {
                                        panic!(
                                            "{}",
                                            may_agent::tui::app::ERR_TOOL_RESPONSE_SEND.trim()
                                        )
                                    });
                                }
                            }
                            ResponseCommit::Lost(committed) => {
                                if let Some(request) = request {
                                    request.respond(committed).unwrap_or_else(|_| {
                                        panic!(
                                            "{}",
                                            may_agent::tui::app::ERR_TOOL_RESPONSE_SEND.trim()
                                        )
                                    });
                                }
                                app.chat.push_notice(
                                    "That request was already answered elsewhere; the run continues with that decision, not yours",
                                );
                            }
                            ResponseCommit::Withdrawn => app.chat.push_notice(
                                "That request was withdrawn; your decision was not sent",
                            ),
                        }
                    }
                    Some(SendAction::RespondPermission {
                        request_id,
                        approved,
                    }) => {
                        runtime_deps
                            .resolve_permission_response(app, &request_id, approved)
                            .await?;
                    }
                    Some(SendAction::SkillInstall { repo }) => {
                        let tx = events.sender();
                        let may_dir = app.session_manager.may_dir().to_path_buf();
                        let profile_id = app
                            .session_manager
                            .current_profile_id()
                            .map(ToOwned::to_owned)
                            .expect("session manager must always have a current profile");
                        app.set_status(format!("Installing from {repo}..."));
                        spawn(async move {
                            let home_paths = may_agent::MayHomePaths::new(may_dir);
                            let manager = SkillManager::from_profile_home(
                                &home_paths.profile_home(profile_id.as_str()),
                            );
                            let result = manager.install_from_spec(&repo).await;
                            // Refresh skill list after install
                            let final_result = match result {
                                Ok(_) => manager.list_skills().await,
                                Err(e) => Err(e),
                            };
                            let _ = tx
                                .send(AppEvent::SkillInstalled(
                                    final_result.map_err(may_agent::tui::error::TuiError::from),
                                ))
                                .await;
                        })
                        .detach();
                    }
                    Some(SendAction::SkillDelete { dir_name }) => {
                        let tx = events.sender();
                        let may_dir = app.session_manager.may_dir().to_path_buf();
                        let profile_id = app
                            .session_manager
                            .current_profile_id()
                            .map(ToOwned::to_owned)
                            .expect("session manager must always have a current profile");
                        app.set_status(format!("Deleting {dir_name}..."));
                        spawn(async move {
                            let home_paths = may_agent::MayHomePaths::new(may_dir);
                            let manager = SkillManager::from_profile_home(
                                &home_paths.profile_home(profile_id.as_str()),
                            );
                            let result = manager.delete_skill(&dir_name).await;
                            // Refresh skill list after delete
                            let final_result = match result {
                                Ok(()) => manager.list_skills().await,
                                Err(e) => Err(e),
                            };
                            let _ = tx
                                .send(AppEvent::SkillDeleted(
                                    final_result.map_err(may_agent::tui::error::TuiError::from),
                                ))
                                .await;
                        })
                        .detach();
                    }
                    Some(SendAction::RunBash {
                        call_id,
                        command,
                        secrets,
                    }) => {
                        let tx = events.sender();
                        let cwd = app.cwd.clone();
                        let patterns = app.secret_patterns.clone();
                        spawn(async move {
                            let mut outcome = blocking::unblock(move || {
                                may_agent::bash::run_bash_command(
                                    &command, &cwd, &secrets, &patterns,
                                )
                            })
                            .await;
                            outcome.call_id = call_id;
                            let _ = tx.send(AppEvent::BashFinished(Box::new(outcome))).await;
                        })
                        .detach();
                    }
                    Some(SendAction::StoreSecret { key, value }) => {
                        let tx = events.sender();
                        let may_dir = app.session_manager.may_dir().to_path_buf();
                        spawn(async move {
                            let store_dir = may_dir.clone();
                            let store_key = key.clone();
                            let result = blocking::unblock(move || {
                                may_agent::secrets::SecretStore::new(&store_dir)
                                    .set(&store_key, &value)
                                    .map_err(|error| error.to_string())
                            })
                            .await;
                            let _ = tx.send(AppEvent::SecretStored { key, result }).await;
                        })
                        .detach();
                    }
                    // SubmitOpenrouterCode is consumed inside
                    // `run_openrouter_manual`'s own event loop.
                    Some(SendAction::SubmitOpenrouterCode { .. }) | None => {}
                }
                Ok::<LoopFlow, anyhow::Error>(LoopFlow::Continue)
                }
                .await;
                    if app.settle(dispatched) == Some(LoopFlow::Quit) {
                        should_quit = true;
                        break;
                    }
                }
                phases.event = ev_start.elapsed();
                if should_quit {
                    break;
                }
            }
        }

        // Report a stall whenever one busy iteration exceeded the jank
        // threshold; the log carries the render breakdown for repro.
        may_agent::tui::perf::report(
            jank_threshold,
            &phases,
            &app.frame_stats,
            app.scroll,
            app.chat_layout.plain_len(),
            events.backlog(),
            event_kind,
        );
    }

    let session = app.session_manager.current();
    let summary = match session {
        Some(session) if session.persisted => Some(ExitSummary {
            session_id: session.id.as_str().to_string(),
            agent_running: agent_left_running,
        }),
        Some(_) => {
            // The session never reached the daemon: nothing to resume, and its
            // scratch dirs go with it.
            discard_ephemeral_session(app).await;
            None
        }
        None => None,
    };
    Ok(LoopExit {
        summary,
        relaunch: relaunching,
    })
}

/// Run the GitHub Copilot OAuth device flow.
async fn run_copilot_auth<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    use aither_copilot::auth;
    use may_agent::copilot::save_copilot_token;

    app.start_copilot_auth();
    draw_frame(terminal, app)?;

    let device_code = match auth::request_device_code().await {
        Ok(dc) => dc,
        Err(e) => {
            app.copilot_auth_failed(e.to_string());
            wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::CopilotAuth)
                .await?;
            return Ok(());
        }
    };

    app.set_copilot_device_code(
        device_code.user_code.clone(),
        device_code.verification_uri.clone(),
    );
    draw_frame(terminal, app)?;

    let poll_interval = std::time::Duration::from_secs(device_code.interval.max(5));

    loop {
        let deadline = tokio::time::Instant::now() + poll_interval;

        loop {
            let timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
            if timeout.is_zero() {
                break;
            }

            let event_timeout = timeout.min(std::time::Duration::from_millis(100));
            match tokio::time::timeout(event_timeout, events.next()).await {
                Ok(Some(event)) => {
                    if let Some(action) = app.handle_event(event)? {
                        match action {
                            SendAction::Quit => return Ok(()),
                            SendAction::OpenCopilotAuthUrl { url, code } => {
                                open_url_in_background(url, Some(code));
                            }
                            _ => {}
                        }
                    }
                    if !matches!(app.mode, may_agent::tui::AppMode::CopilotAuth) {
                        return Ok(());
                    }
                    draw_frame(terminal, app)?;
                }
                Ok(None) => return Ok(()),
                Err(_) => {}
            }
        }

        match auth::try_get_token(&device_code.device_code).await {
            Ok(token) => {
                if let Err(e) = save_copilot_token(&token).await {
                    app.copilot_auth_failed(format!("Failed to save token: {e}"));
                    wait_for_auth_dismiss(
                        app,
                        events,
                        terminal,
                        may_agent::tui::AppMode::CopilotAuth,
                    )
                    .await?;
                    return Ok(());
                }
                if let Err(e) = app.config.ensure_authenticated_provider(
                    "copilot",
                    may_agent::config::ProviderType::Copilot,
                ) {
                    app.copilot_auth_failed(e.to_string());
                    wait_for_auth_dismiss(
                        app,
                        events,
                        terminal,
                        may_agent::tui::AppMode::CopilotAuth,
                    )
                    .await?;
                    return Ok(());
                }
                app.config_state.load_providers(&app.config);
                if let Err(e) = app.config.clone().save().await {
                    tracing::error!("Failed to save config: {}", e);
                }
                app.copilot_auth_success();
                wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::CopilotAuth)
                    .await?;
                return Ok(());
            }
            Err(aither_copilot::CopilotError::AuthorizationPending) => {
                draw_frame(terminal, app)?;
            }
            Err(e) => {
                app.copilot_auth_failed(e.to_string());
                wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::CopilotAuth)
                    .await?;
                return Ok(());
            }
        }
    }
}

/// Configure a forge host's login and wait for the result to be dismissed.
async fn run_forge_configure(
    app: &mut App,
    request: may_agent::daemon::forge_auth::ConfigureForgeAuthRequest,
) -> anyhow::Result<()> {
    let host = request.host.clone();
    app.set_persistent_status(format!("Signing in to {host}…"));
    let result = match app.session_manager.daemon_handle() {
        Ok(client) => client
            .forge_auth_configure(&request)
            .await
            .map_err(|e| e.to_string()),
        Err(error) => Err(format!("the daemon is not reachable: {error}")),
    };
    app.clear_persistent_status();
    match result {
        Ok(status) => app.set_status(format!(
            "{host} signed in{}",
            if status.authenticated {
                ""
            } else {
                " (unverified)"
            }
        )),
        Err(error) => app
            .chat
            .push_error(&format!("{host} login failed: {error}")),
    }
    Ok(())
}

/// Disconnect a forge host and wait for the result to be dismissed.
async fn run_forge_logout(app: &mut App, host: String) -> anyhow::Result<()> {
    app.set_persistent_status(format!("Signing out of {host}…"));
    let result = match app.session_manager.daemon_handle() {
        Ok(client) => client
            .forge_auth_logout(&host)
            .await
            .map_err(|e| e.to_string()),
        Err(error) => Err(format!("the daemon is not reachable: {error}")),
    };
    app.clear_persistent_status();
    match result {
        Ok(()) => app.set_status(format!("{host} signed out")),
        Err(error) => app
            .chat
            .push_error(&format!("{host} sign-out failed: {error}")),
    }
    Ok(())
}

/// Run a forge host's OAuth device flow: start it, show the device code in
/// the forge screen, and poll until the user authorizes or closes it.
async fn run_forge_oauth<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
    host: String,
    client_id: String,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    use may_agent::daemon::forge_auth as api;

    let client = match app.session_manager.daemon_handle() {
        Ok(client) => client,
        Err(error) => {
            app.chat
                .push_error(&format!("the daemon is not reachable: {error}"));
            return Ok(());
        }
    };
    app.set_persistent_status(format!("Starting the {host} device flow…"));
    let device = client
        .forge_auth_oauth_start(&api::ForgeOauthStartRequest {
            host: host.clone(),
            kind: None,
            client_id: Some(client_id),
        })
        .await;
    app.clear_persistent_status();
    let device = match device {
        Ok(device) => device,
        Err(error) => {
            app.chat
                .push_error(&format!("{host} device flow did not start: {error}"));
            return Ok(());
        }
    };
    app.mode = may_agent::tui::AppMode::ForgeAuth;
    app.forge_auth = Some(may_agent::tui::state::ForgeAuthStep::Device {
        host: host.clone(),
        device_code: device.device_code.clone(),
        user_code: device.user_code.clone(),
        verification_uri: device
            .verification_uri_complete
            .clone()
            .unwrap_or_else(|| device.verification_uri.clone()),
        status: "pending".to_string(),
    });
    draw_frame(terminal, app)?;
    let mut interval = std::time::Duration::from_secs(device.interval_secs.max(1));
    loop {
        let event = tokio::select! {
            () = tokio::time::sleep(interval) => None,
            event = events.next() => event,
        };
        if let Some(event) = event {
            if matches!(app.handle_event(event)?, Some(SendAction::Quit)) {
                return Ok(());
            }
            if !matches!(app.mode, may_agent::tui::AppMode::ForgeAuth) {
                return Ok(());
            }
            draw_frame(terminal, app)?;
            continue;
        }
        match client
            .forge_auth_oauth_poll(&host, &device.device_code)
            .await
        {
            Ok(poll) => {
                use may_agent::daemon::forge_auth::ForgeOauthPollStatus as Status;
                match poll.status {
                    Status::Authorized => {
                        app.forge_auth = None;
                        app.mode = may_agent::tui::AppMode::Login;
                        app.set_status(format!("{host} signed in"));
                        return Ok(());
                    }
                    Status::Pending | Status::SlowDown => {
                        interval = std::time::Duration::from_secs(poll.retry_after_secs.max(1));
                        if let Some(may_agent::tui::state::ForgeAuthStep::Device {
                            status, ..
                        }) = app.forge_auth.as_mut()
                        {
                            *status = match poll.status {
                                Status::SlowDown => "slowing down".to_string(),
                                _ => "pending".to_string(),
                            };
                        }
                    }
                }
            }
            Err(error) => {
                app.forge_auth = None;
                app.mode = may_agent::tui::AppMode::Login;
                app.chat
                    .push_error(&format!("{host} device flow failed: {error}"));
                return Ok(());
            }
        }
        draw_frame(terminal, app)?;
    }
}

/// Run the `ChatGPT` subscription OAuth flow.
///
/// Uses the PKCE browser loopback on localhost:1455. Over SSH (where the
/// redirect cannot reach this machine) or when the listener fails to bind,
/// falls back to `OpenAI`'s device-authorization flow.
async fn run_chatgpt_auth<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    use aither_codex::auth;

    app.start_chatgpt_auth();
    draw_frame(terminal, app)?;

    let over_ssh =
        std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some();
    if over_ssh {
        return run_chatgpt_device_auth(app, events, terminal).await;
    }

    let pkce = auth::Pkce::generate();
    let url = pkce.authorize_url();
    app.set_chatgpt_auth_url(url.clone());
    draw_frame(terminal, app)?;
    open_url_in_background(url, None);

    let listener = auth::listen_for_callback(pkce.state());
    tokio::pin!(listener);

    let code = loop {
        tokio::select! {
            result = &mut listener => match result {
                Ok(code) => break code,
                Err(e) => {
                    tracing::warn!(
                        "OAuth loopback listener failed, falling back to device flow: {e}"
                    );
                    app.start_chatgpt_auth();
                    return run_chatgpt_device_auth(app, events, terminal).await;
                }
            },
            event = events.next() => match event {
                Some(event) => {
                    if let Some(action) = app.handle_event(event)? {
                        match action {
                            SendAction::Quit => return Ok(()),
                            SendAction::OpenChatgptAuthUrl { url, .. } => {
                                open_url_in_background(url, None);
                            }
                            _ => {}
                        }
                    }
                    if !matches!(app.mode, may_agent::tui::AppMode::ChatgptAuth) {
                        return Ok(());
                    }
                    draw_frame(terminal, app)?;
                }
                None => return Ok(()),
            }
        }
    };

    let credentials = match auth::exchange_code(&code, pkce.verifier()).await {
        Ok(credentials) => credentials,
        Err(e) => {
            app.chatgpt_auth_failed(e.to_string());
            wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::ChatgptAuth)
                .await?;
            return Ok(());
        }
    };
    finish_chatgpt_auth(app, events, terminal, credentials).await
}

/// Device-authorization variant of the `ChatGPT` OAuth flow.
async fn run_chatgpt_device_auth<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    use aither_codex::auth;

    let device = match auth::request_device_code().await {
        Ok(device) => device,
        Err(e) => {
            app.chatgpt_auth_failed(e.to_string());
            wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::ChatgptAuth)
                .await?;
            return Ok(());
        }
    };
    app.set_chatgpt_device_code(
        device.user_code.clone(),
        aither_codex::constant::DEVICE_VERIFICATION_URL.to_string(),
    );
    draw_frame(terminal, app)?;

    let poll_interval = std::time::Duration::from_secs(
        device
            .interval
            .as_deref()
            .and_then(|raw| raw.parse().ok())
            .unwrap_or(5)
            .max(3),
    );

    let (code, verifier) = loop {
        let deadline = tokio::time::Instant::now() + poll_interval;

        loop {
            let timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
            if timeout.is_zero() {
                break;
            }
            let event_timeout = timeout.min(std::time::Duration::from_millis(100));
            match tokio::time::timeout(event_timeout, events.next()).await {
                Ok(Some(event)) => {
                    if let Some(action) = app.handle_event(event)?
                        && matches!(action, SendAction::Quit)
                    {
                        return Ok(());
                    }
                    if !matches!(app.mode, may_agent::tui::AppMode::ChatgptAuth) {
                        return Ok(());
                    }
                    draw_frame(terminal, app)?;
                }
                Ok(None) => return Ok(()),
                Err(_) => {}
            }
        }

        match auth::poll_device_code(&device.device_auth_id, &device.user_code).await {
            Ok(result) => break result,
            Err(aither_codex::CodexError::AuthorizationPending) => {
                draw_frame(terminal, app)?;
            }
            Err(e) => {
                app.chatgpt_auth_failed(e.to_string());
                wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::ChatgptAuth)
                    .await?;
                return Ok(());
            }
        }
    };

    let credentials = match auth::exchange_code(&code, &verifier).await {
        Ok(credentials) => credentials,
        Err(e) => {
            app.chatgpt_auth_failed(e.to_string());
            wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::ChatgptAuth)
                .await?;
            return Ok(());
        }
    };
    finish_chatgpt_auth(app, events, terminal, credentials).await
}

/// Persist credentials and register the `chatgpt` provider after OAuth success.
async fn finish_chatgpt_auth<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
    credentials: aither_codex::auth::CodexCredentials,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    if let Err(e) = may_agent::chatgpt::save_credentials(&credentials).await {
        app.chatgpt_auth_failed(format!("Failed to save credentials: {e}"));
        wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::ChatgptAuth).await?;
        return Ok(());
    }
    if let Err(e) = app
        .config
        .ensure_authenticated_provider("chatgpt", may_agent::config::ProviderType::Chatgpt)
    {
        app.chatgpt_auth_failed(e.to_string());
        wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::ChatgptAuth).await?;
        return Ok(());
    }
    app.config_state.load_providers(&app.config);
    if let Err(e) = app.config.clone().save().await {
        tracing::error!("Failed to save config: {}", e);
    }
    app.chatgpt_auth_success();
    wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::ChatgptAuth).await?;
    Ok(())
}

/// Run one cancellable step of `/login quotio`.
///
/// The operation stays a future racing terminal input: Esc changes the mode,
/// which drops the operation. Helper children use `kill_on_drop`, so a
/// cancelled schema/quota process does not survive the flow.
async fn run_quotio_operation<T, F, B>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
    step: may_agent::tui::state::QuotioAuthStep,
    operation: F,
) -> anyhow::Result<Option<T>>
where
    F: Future<Output = anyhow::Result<T>>,
    B: Backend + io::Write,
    B::Error: Send + Sync + 'static,
{
    app.quotio_auth_step(step);
    draw_frame(terminal, app)?;
    tokio::pin!(operation);
    loop {
        tokio::select! {
            result = &mut operation => {
                return match result {
                    Ok(value) => Ok(Some(value)),
                    Err(error) => {
                        app.quotio_auth_failed(step, format!("{error:#}"));
                        wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::QuotioAuth).await?;
                        Ok(None)
                    }
                };
            }
            event = events.next() => {
                match event {
                    Some(event) => {
                        if let Some(action) = app.handle_event(event)?
                            && matches!(action, SendAction::Quit)
                        {
                            return Ok(None);
                        }
                        if !matches!(app.mode, may_agent::tui::AppMode::QuotioAuth) {
                            return Ok(None);
                        }
                        draw_frame(terminal, app)?;
                    }
                    None => return Ok(None),
                }
            }
        }
    }
}

/// Put a non-operation failure on the Quotio result screen.
async fn fail_quotio_auth<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
    step: may_agent::tui::state::QuotioAuthStep,
    error: impl std::fmt::Display,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    app.quotio_auth_failed(step, error.to_string());
    wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::QuotioAuth).await
}

/// Connect Quotio without installing or copying its helper.
///
/// The helper remains inside Quotio.app. This flow verifies it in place,
/// probes schema-2 offline, explicitly imports a `CLIProxyAPI` client key,
/// validates that key through `/models`, then writes the `quotio` provider.
async fn run_quotio_auth<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    use may_agent::tui::state::QuotioAuthStep as Step;

    app.start_quotio_auth();
    draw_frame(terminal, app)?;

    macro_rules! step {
        ($step:expr, $operation:expr) => {
            match run_quotio_operation(app, events, terminal, $step, $operation).await? {
                Some(value) => value,
                None => return Ok(()),
            }
        };
    }

    let timeout = app.config.quotio.query_timeout;
    let quotio_config = app.config.quotio.clone();
    let helper = step!(Step::CheckingApp, async move {
        may_quotio::resolve_helper(&quotio_config)
            .await
            .map_err(anyhow::Error::from)
    });

    let version_path = helper.helper_path.clone();
    let version = step!(Step::VerifyingHelper, async move {
        may_quotio::verify_helper_signature(&version_path).await?;
        may_quotio::version(&version_path, timeout)
            .await
            .map_err(anyhow::Error::from)
    });
    let probe_path = helper.helper_path.clone();
    step!(Step::CheckingSchema, async move {
        may_quotio::verify_helper_signature(&probe_path).await?;
        may_quotio::probe_schema2(&probe_path, timeout)
            .await
            .map_err(anyhow::Error::from)
    });

    let Some(config_path) = app
        .config
        .quotio
        .cli_proxy_config
        .clone()
        .or_else(may_quotio::default_cli_proxy_config_path)
    else {
        return fail_quotio_auth(
            app,
            events,
            terminal,
            Step::ImportingKey,
            "home directory not found",
        )
        .await;
    };
    let import_path = config_path.clone();
    let keys = step!(Step::ImportingKey, async move {
        may_quotio::import_client_keys(&import_path)
            .await
            .map_err(anyhow::Error::from)
    });

    let default_base_url = may_agent::config::ProviderType::Quotio
        .base_url()
        .unwrap_or("http://127.0.0.1:8317/v1")
        .to_string();
    let base_url = app
        .config
        .provider
        .get("quotio")
        .filter(|instance| {
            instance.resolve_type("quotio") == may_agent::config::ProviderType::Quotio
        })
        .and_then(|instance| instance.effective_base_url("quotio").map(str::to_string))
        .unwrap_or(default_base_url);
    let imported = step!(Step::CheckingModels, async move {
        let mut last_error = "no candidate keys".to_string();
        for api_key in keys {
            match may_quotio::validate_client_key(&base_url, &api_key).await {
                Ok(model_count) => {
                    return Ok((api_key, model_count));
                }
                Err(error) => last_error = error.to_string(),
            }
        }
        Err(anyhow::Error::from(may_quotio::QuotioError::KeyRejected(
            last_error,
        )))
    });
    let (api_key, model_count) = imported;

    let mut updated_config = app.config.clone();
    if let Err(error) = updated_config
        .ensure_authenticated_provider("quotio", may_agent::config::ProviderType::Quotio)
    {
        return fail_quotio_auth(app, events, terminal, Step::CheckingModels, error).await;
    }
    if let Some(instance) = updated_config.provider.get_mut("quotio") {
        instance.api_key = Some(api_key);
        instance.enabled = true;
    }
    if let Err(error) = updated_config.save().await {
        return fail_quotio_auth(app, events, terminal, Step::CheckingModels, error).await;
    }
    app.config = updated_config;
    app.config_state.load_providers(&app.config);
    app.quotio_auth_success(version, helper.app_version.clone(), model_count);
    wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::QuotioAuth).await
}

/// Wait for the user to dismiss the auth result screen.
async fn wait_for_auth_dismiss<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
    auth_mode: may_agent::tui::AppMode,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    draw_frame(terminal, app)?;

    loop {
        if let Some(event) = events.next().await {
            app.handle_event(event)?;
            if mem::discriminant(&app.mode) != mem::discriminant(&auth_mode) {
                break;
            }
        }
        draw_frame(terminal, app)?;
    }

    Ok(())
}

/// Run the xAI Grok subscription OAuth flow (device authorization).
async fn run_grok_auth<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    use may_agent::grok::{self, GrokAuthError};

    app.start_grok_auth();
    draw_frame(terminal, app)?;

    macro_rules! fail {
        ($error:expr) => {{
            app.grok_auth_failed($error);
            wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::GrokAuth).await?;
            return Ok(());
        }};
    }

    let endpoint = match grok::token_endpoint().await {
        Ok(endpoint) => endpoint,
        Err(e) => fail!(e.to_string()),
    };
    let device = match grok::request_device_code().await {
        Ok(device) => device,
        Err(e) => fail!(e.to_string()),
    };

    let url = device
        .verification_uri_complete
        .clone()
        .unwrap_or_else(|| device.verification_uri.clone());
    app.set_grok_device_code(device.user_code.clone(), url);
    draw_frame(terminal, app)?;

    let credentials = loop {
        let deadline = tokio::time::Instant::now() + device.interval;

        loop {
            let timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
            if timeout.is_zero() {
                break;
            }
            let event_timeout = timeout.min(std::time::Duration::from_millis(100));
            match tokio::time::timeout(event_timeout, events.next()).await {
                Ok(Some(event)) => {
                    if let Some(action) = app.handle_event(event)? {
                        match action {
                            SendAction::Quit => return Ok(()),
                            SendAction::OpenGrokAuthUrl { url, code } => {
                                open_url_in_background(url, Some(code));
                            }
                            _ => {}
                        }
                    }
                    if !matches!(app.mode, may_agent::tui::AppMode::GrokAuth) {
                        return Ok(());
                    }
                    draw_frame(terminal, app)?;
                }
                Ok(None) => return Ok(()),
                Err(_) => {}
            }
        }

        match grok::poll_device_code(&endpoint, &device.device_code).await {
            Ok(mut credentials) => {
                credentials.email = grok::fetch_account_email(&credentials.access_token).await;
                break credentials;
            }
            Err(GrokAuthError::AuthorizationPending) => {
                draw_frame(terminal, app)?;
            }
            Err(e) => fail!(e.to_string()),
        }
    };

    if let Err(e) = grok::save_credentials(&credentials).await {
        fail!(format!("Failed to save credentials: {e}"));
    }
    if let Err(e) = app
        .config
        .ensure_authenticated_provider("grok", may_agent::config::ProviderType::Grok)
    {
        fail!(e.to_string());
    }
    app.config_state.load_providers(&app.config);
    if let Err(e) = app.config.clone().save().await {
        tracing::error!("Failed to save config: {e}");
    }
    app.grok_auth_success();
    wait_for_auth_dismiss(app, events, terminal, may_agent::tui::AppMode::GrokAuth).await?;
    Ok(())
}

/// Run the `OpenRouter` OAuth login flow.
///
/// PKCE authorization plus a loopback listener on `localhost:54549`; the
/// callback code exchanges for a durable `sk-or-` API key stored as the
/// provider's `api_key`. Over SSH — where the loopback redirect cannot reach
/// this machine — or when the listener fails to bind, the screen switches to
/// manual entry: the pasted redirect URL or code goes through the same
/// exchange, and a pasted `sk-or-` key is validated directly.
async fn run_openrouter_auth<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    use may_agent::openrouter;

    app.start_openrouter_auth();
    draw_frame(terminal, app)?;

    let pkce = openrouter::Pkce::generate();
    let url = pkce.authorize_url();

    let over_ssh =
        std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some();
    if over_ssh {
        app.set_openrouter_manual_entry(url);
        return run_openrouter_manual(app, events, terminal, pkce).await;
    }

    app.set_openrouter_auth_url(url.clone());
    draw_frame(terminal, app)?;
    open_url_in_background(url.clone(), None);

    let listener = openrouter::listen_for_callback();
    tokio::pin!(listener);

    let code = loop {
        tokio::select! {
            result = &mut listener => match result {
                Ok(code) => break code,
                Err(e) => {
                    tracing::warn!(
                        "OpenRouter loopback listener failed, switching to manual entry: {e}"
                    );
                    app.set_openrouter_manual_entry(url);
                    return run_openrouter_manual(app, events, terminal, pkce).await;
                }
            },
            event = events.next() => match event {
                Some(event) => {
                    if let Some(action) = app.handle_event(event)? {
                        match action {
                            SendAction::Quit => return Ok(()),
                            SendAction::OpenOpenrouterAuthUrl { url } => {
                                open_url_in_background(url, None);
                            }
                            _ => {}
                        }
                    }
                    if !matches!(app.mode, may_agent::tui::AppMode::OpenrouterAuth) {
                        return Ok(());
                    }
                    draw_frame(terminal, app)?;
                }
                None => return Ok(()),
            }
        }
    };

    finish_openrouter_code(app, events, terminal, &code, pkce.verifier()).await
}

/// Manual-entry variant of the `OpenRouter` login: wait for the pasted text
/// and resolve it — `sk-or-` key, callback URL, or bare code.
async fn run_openrouter_manual<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
    pkce: may_agent::openrouter::Pkce,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    use may_agent::openrouter;

    macro_rules! fail {
        ($error:expr) => {{
            app.openrouter_auth_failed($error);
            wait_for_auth_dismiss(
                app,
                events,
                terminal,
                may_agent::tui::AppMode::OpenrouterAuth,
            )
            .await?;
            return Ok(());
        }};
    }

    draw_frame(terminal, app)?;
    loop {
        let Some(event) = events.next().await else {
            return Ok(());
        };
        if let Some(action) = app.handle_event(event)? {
            match action {
                SendAction::Quit => return Ok(()),
                SendAction::OpenOpenrouterAuthUrl { url } => {
                    open_url_in_background(url, None);
                }
                SendAction::SubmitOpenrouterCode { input } => {
                    let input = input.trim().to_string();
                    if openrouter::is_api_key(&input) {
                        if let Err(e) = openrouter::validate_api_key(&input).await {
                            fail!(e.to_string());
                        }
                        return finish_openrouter_key(app, events, terminal, input).await;
                    }
                    match openrouter::code_from_pasted(&input) {
                        Ok(code) => {
                            return finish_openrouter_code(
                                app,
                                events,
                                terminal,
                                &code,
                                pkce.verifier(),
                            )
                            .await;
                        }
                        Err(e) => fail!(e.to_string()),
                    }
                }
                _ => {}
            }
        }
        if !matches!(app.mode, may_agent::tui::AppMode::OpenrouterAuth) {
            return Ok(());
        }
        draw_frame(terminal, app)?;
    }
}

/// Exchange a callback code for the `OpenRouter` API key and persist it.
async fn finish_openrouter_code<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
    code: &str,
    verifier: &str,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    match may_agent::openrouter::exchange_code(code, verifier).await {
        Ok(key) => finish_openrouter_key(app, events, terminal, key).await,
        Err(e) => {
            app.openrouter_auth_failed(e.to_string());
            wait_for_auth_dismiss(
                app,
                events,
                terminal,
                may_agent::tui::AppMode::OpenrouterAuth,
            )
            .await?;
            Ok(())
        }
    }
}

/// Register the `openrouter` provider with its `sk-or-` API key.
async fn finish_openrouter_key<B: Backend + io::Write>(
    app: &mut App,
    events: &mut EventHandler,
    terminal: &mut Terminal<B>,
    key: String,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    macro_rules! fail {
        ($error:expr) => {{
            app.openrouter_auth_failed($error);
            wait_for_auth_dismiss(
                app,
                events,
                terminal,
                may_agent::tui::AppMode::OpenrouterAuth,
            )
            .await?;
            return Ok(());
        }};
    }

    if let Err(e) = app
        .config
        .ensure_authenticated_provider("openrouter", may_agent::config::ProviderType::OpenRouter)
    {
        fail!(e.to_string());
    }
    if let Some(instance) = app.config.provider.get_mut("openrouter") {
        instance.api_key = Some(key);
    }
    app.config_state.load_providers(&app.config);
    if let Err(e) = app.config.clone().save().await {
        tracing::error!("Failed to save config: {e}");
    }
    app.openrouter_auth_success();
    wait_for_auth_dismiss(
        app,
        events,
        terminal,
        may_agent::tui::AppMode::OpenrouterAuth,
    )
    .await?;
    Ok(())
}

/// The `[daemon] port` a `rest`/`gui` run serves on: the pinned one, or a
/// free port picked now and pinned into the configuration.
async fn pinned_port() -> anyhow::Result<u16> {
    use anyhow::Context as _;
    let mut config = may_agent::config::MayConfig::load().await?;
    if let Some(port) = config.daemon.port {
        return Ok(port);
    }
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .context("no TCP port is free for the May listener")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    config.daemon.port = Some(port);
    config.save().await?;
    Ok(port)
}

/// Whether `error`'s cause chain holds an address-in-use bind failure.
fn addr_in_use(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse)
    })
}

/// `may rest`: the daemon in the foreground, serving the API on its TCP
/// listener — the pinned `[daemon] port`, pinned on the first run.
async fn run_rest(args: cli::RestArgs) -> anyhow::Result<()> {
    let (addr, pinned) = match args.port {
        Some(port) => (std::net::SocketAddr::new(args.host, port), false),
        None => (
            std::net::SocketAddr::new(args.host, pinned_port().await?),
            true,
        ),
    };
    may_agent::daemon::run_daemon(may_agent::daemon::DaemonOptions {
        mode: may_agent::daemon::DaemonMode::Rest,
        tcp: Some(addr),
    })
    .await
    .map_err(|error| {
        if pinned && addr_in_use(&error) {
            anyhow::anyhow!(
                "{addr} is already in use — change [daemon] port in {} or free the port",
                may_agent::config::MayConfig::config_path().map_or_else(
                    |_| "~/.may/config.toml".to_string(),
                    |path| path.display().to_string()
                ),
            )
        } else {
            error
        }
    })
}

/// `may gui`: make sure the daemon runs with its web UI listener, then
/// open it. The pinned `[daemon] port` applies, else the daemon picks a
/// free port and pins it.
async fn open_gui(port: Option<u16>) -> anyhow::Result<()> {
    if !cfg!(feature = "ui") {
        anyhow::bail!(
            "`may gui` requires the `ui` cargo feature; use `may rest` for the REST API server"
        );
    }
    let paths = may_agent::daemon::DaemonPaths::user()?;
    let client =
        may_agent::daemon::lifecycle::ensure_running(&paths, |line| eprintln!("{line}")).await?;
    // An explicit `--port` pins it; without one the pinned `[daemon] port`
    // applies (`null` lets the daemon pick and pin a free port).
    let port = match port {
        Some(port) => Some(port),
        None => may_agent::config::MayConfig::load().await?.daemon.port,
    };
    let bound: may_agent::daemon::LocalListenerResponse = client
        .put(
            "/api/daemon/local-listener",
            &serde_json::json!({ "port": port }),
        )
        .await
        .map_err(|error| anyhow::anyhow!("{}", error.reason()))?;
    let url = format!("http://127.0.0.1:{}", bound.port);
    eprintln!("May web UI: {url}");
    if let Err(error) = open::that(&url) {
        eprintln!("Open {url} in a browser ({error}).");
    }
    Ok(())
}

/// `may daemon [install|uninstall|status|stop]`.
async fn run_daemon_command(command: cli::DaemonCommand) -> anyhow::Result<()> {
    use may_agent::daemon::{DaemonOptions, DaemonPaths, lifecycle};

    let paths = DaemonPaths::user()?;
    match command {
        cli::DaemonCommand::Run => may_agent::daemon::run_daemon(DaemonOptions::new()).await,
        cli::DaemonCommand::Install => {
            let path = lifecycle::install(&paths).await?;
            eprintln!(
                "Installed the May daemon as a login service: {}",
                path.display()
            );
            Ok(())
        }
        cli::DaemonCommand::Uninstall => {
            match lifecycle::uninstall().await? {
                Some(path) => eprintln!("Removed the May daemon login service: {}", path.display()),
                None => eprintln!("The May daemon is not installed as a login service."),
            }
            Ok(())
        }
        cli::DaemonCommand::Stop => {
            if lifecycle::stop(&paths).await? {
                eprintln!("Stopped the May daemon.");
            } else {
                eprintln!("The May daemon is not running.");
            }
            Ok(())
        }
        cli::DaemonCommand::Restart => {
            lifecycle::stop(&paths).await?;
            lifecycle::ensure_running(&paths, |step| eprintln!("{step}")).await?;
            eprintln!("The May daemon runs this build.");
            Ok(())
        }
        cli::DaemonCommand::Start => {
            lifecycle::ensure_running(&paths, |step| eprintln!("{step}")).await?;
            eprintln!("The May daemon runs this build.");
            Ok(())
        }
        cli::DaemonCommand::Status => {
            let client = may_agent::client::DaemonClient::new(paths.socket());
            match client.health().await {
                Ok(health) => {
                    println!("May daemon running (pid {}).", health.pid);
                    println!(
                        "Login service: {}.",
                        if lifecycle::installed() {
                            "installed"
                        } else {
                            "not installed"
                        }
                    );
                    println!(
                        "Search index: {} change(s) pending{}.",
                        health.search_index.pending,
                        health
                            .search_index
                            .last_error
                            .map_or_default(|error| format!("; last error: {error}"))
                    );
                    if let Some(addr) = health.local_listener {
                        println!("TCP listener: http://{addr}");
                    }
                }
                Err(_) => println!("May daemon not running."),
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Terminal-bound tool chains poll deep enough that the pthread default
    /// (512 KiB on macOS) aborts them; workers must carry the configured stack.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn tokio_workers_carry_the_configured_stack() {
        let measured = tokio_runtime().expect("runtime builds").block_on(async {
            tokio::spawn(async { worker_stack_bytes() })
                .await
                .expect("worker task joins")
        });
        assert!(
            measured >= WORKER_STACK_BYTES,
            "tokio worker stack {measured} below configured {WORKER_STACK_BYTES}"
        );
    }

    #[cfg(target_os = "macos")]
    fn worker_stack_bytes() -> usize {
        // SAFETY: reads this thread's own stack size; always safe to call.
        unsafe { libc::pthread_get_stacksize_np(libc::pthread_self()) }
    }

    #[cfg(target_os = "linux")]
    fn worker_stack_bytes() -> usize {
        // SAFETY: attr is written by pthread_getattr_np, read, then destroyed.
        unsafe {
            let mut attr = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
            assert_eq!(
                libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr()),
                0
            );
            let attr = attr.assume_init();
            let mut size = 0usize;
            assert_eq!(
                libc::pthread_attr_getstacksize(&raw const attr, &raw mut size),
                0
            );
            let mut attr = attr;
            libc::pthread_attr_destroy(&raw mut attr);
            size
        }
    }
}
