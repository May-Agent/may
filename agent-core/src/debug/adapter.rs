//! Debug adapter discovery, runtime auto-detection, and fail-fast unsupported-runtime checks.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Minimum GNU GDB major version that supports `--interpreter=dap`.
const MIN_GDB_DAP_MAJOR: u32 = 14;

/// Bounded timeout when probing `gdb --version` or `gdb --interpreter=dap`.
const GDB_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Supported DAP debug adapter backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterKind {
    /// LLVM's native DAP adapter (`lldb-dap`, resolved via `PATH` or `xcrun -f lldb-dap` on macOS).
    LldbDap,
    /// GNU Debugger in native DAP mode (`gdb --interpreter=dap`).
    GdbDap,
    /// Go Delve debugger in DAP mode (`dlv dap`).
    DelveDap,
    /// Python `debugpy` adapter running inside the session sandbox over loopback TCP.
    Debugpy,
    /// Direct TCP connection to an already-listening DAP server.
    TcpDirect,
}

impl AdapterKind {
    /// Canonical adapter identifier passed to DAP `initialize`.
    #[must_use]
    pub const fn adapter_id(self) -> &'static str {
        match self {
            Self::LldbDap => "lldb-dap",
            Self::GdbDap => "gdb",
            Self::DelveDap => "dlv",
            Self::Debugpy => "debugpy",
            Self::TcpDirect => "dap-tcp",
        }
    }

    /// Parses an explicit `--adapter` name supplied by the caller.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::UnsupportedRuntime`] for known non-DAP runtimes
    /// (Node/CDP, JVM/JDWP) or [`AdapterError::UnknownAdapter`] for unrecognized names.
    pub fn parse_explicit(raw: &str) -> Result<Self, AdapterError> {
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "lldb" | "lldb-dap" | "lldb-vscode" => Ok(Self::LldbDap),
            "gdb" | "gdb-dap" => Ok(Self::GdbDap),
            "dlv" | "delve" | "go" => Ok(Self::DelveDap),
            "debugpy" | "python" | "python3" | "py" => Ok(Self::Debugpy),
            "tcp" | "dap" => Ok(Self::TcpDirect),
            "node" | "nodejs" | "bun" | "deno" | "cdp" | "js" | "ts" | "javascript"
            | "typescript" => Err(AdapterError::UnsupportedRuntime {
                runtime: "Node/JavaScript (CDP)",
                guidance: "Node, Bun, and Deno speak Chrome DevTools Protocol (CDP) rather than DAP. Start a DAP bridge on loopback and use `debug connect 127.0.0.1:<port>`, or inspect via `node --inspect-brk` / `browser`.",
            }),
            "java" | "jvm" | "jdwp" | "kotlin" | "scala" => Err(AdapterError::UnsupportedRuntime {
                runtime: "JVM (JDWP)",
                guidance: "JVM runtimes speak JDWP rather than DAP. Start a DAP bridge (such as java-debug) on loopback and use `debug connect 127.0.0.1:<port>`, or use `jdb`.",
            }),
            _ => Err(AdapterError::UnknownAdapter(raw.to_owned())),
        }
    }
}

/// Host binary and arguments for spawning a native DAP adapter outside `heel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedNativeAdapter {
    /// Selected adapter kind.
    pub kind: AdapterKind,
    /// Host path to the adapter binary.
    pub program: PathBuf,
    /// Command-line arguments launching the binary in stdio DAP mode.
    pub args: Vec<String>,
}

/// Host debugger backend resolved for one-shot `debug crash` runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedCrashAdapter {
    /// Native stdio DAP adapter (`lldb-dap`, `gdb >= 14 --interpreter=dap`, or `dlv dap`).
    Dap(ResolvedNativeAdapter),
    /// Non-DAP `gdb -batch` fallback used when host `gdb` lacks `--interpreter=dap`.
    GdbBatch {
        /// Host path to the `gdb` binary.
        program: PathBuf,
        /// Parsed `gdb --version` token, when available.
        version: Option<String>,
    },
}

/// Failure selecting or resolving a debug adapter.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdapterError {
    /// Caller requested an unknown adapter name.
    #[error(
        "unknown debug adapter `{0}`; supported adapters are `lldb-dap`, `gdb`, `dlv`, and `debugpy`"
    )]
    UnknownAdapter(String),
    /// Target runtime does not speak DAP natively.
    #[error("unsupported debug runtime {runtime}: {guidance}")]
    UnsupportedRuntime {
        /// Runtime protocol label.
        runtime: &'static str,
        /// Actionable guidance for the agent.
        guidance: &'static str,
    },
    /// Required host adapter binary was not found.
    #[error("{0}")]
    MissingBinary(String),
    /// Attaching directly by PID to a Python process requires a `debugpy` listener.
    #[error(
        "Python processes do not support direct native PID attach without debugpy; launch with `debug launch <script.py>` or start `python3 -m debugpy --listen 127.0.0.1:<port> --wait-for-client <script.py>` and run `debug connect 127.0.0.1:<port>`"
    )]
    PythonAttachRequiresListener,
}

/// Returns `true` when `file_name` names a Python interpreter executable
/// (`python`, `python3`, or versioned `python3.<digits>`, case-insensitive).
#[must_use]
pub fn is_python_executable(file_name: &str) -> bool {
    let base = Path::new(file_name)
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or(file_name);
    let lower = base.to_ascii_lowercase();
    if lower == "python" {
        return true;
    }
    let Some(suffix) = lower.strip_prefix("python3") else {
        return false;
    };
    if suffix.is_empty() {
        return true;
    }
    let Some(digits) = suffix.strip_prefix('.') else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Returns `true` when `program` has a Python script extension (`.py` or `.pyw`, case-insensitive).
#[must_use]
pub fn is_python_script(program: &str) -> bool {
    Path::new(program)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("py") || ext.eq_ignore_ascii_case("pyw"))
}

/// Parses the major version integer from `gdb --version` output.
///
/// Handles standard GNU GDB banners such as `GNU gdb (Ubuntu 12.1-0ubuntu1~22.04.2) 12.1`,
/// `GNU gdb (Debian 13.1-3) 13.1`, `GNU gdb (GDB) 14.2`, and `GNU gdb (GDB) 15.0.50.20240403-git`.
#[must_use]
pub fn parse_gdb_major_version(version_output: &str) -> Option<u32> {
    let token = extract_gdb_version_token(version_output)?;
    token.split(['.', '-']).next()?.parse::<u32>().ok()
}

fn extract_gdb_version_token(version_output: &str) -> Option<&str> {
    let first_line = version_output
        .lines()
        .find(|line| !line.trim().is_empty())?
        .trim();
    if !first_line.to_ascii_lowercase().contains("gdb") {
        return None;
    }
    let token = first_line.split_whitespace().last()?;
    let major = token.split(['.', '-']).next()?;
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(token)
}

fn check_unsupported_runtime(file_name: &str, ext: Option<&str>) -> Result<(), AdapterError> {
    if matches!(ext, Some("js" | "mjs" | "cjs" | "ts" | "tsx"))
        || matches!(file_name, "node" | "nodejs" | "bun" | "deno")
    {
        return Err(AdapterError::UnsupportedRuntime {
            runtime: "Node/JavaScript (CDP)",
            guidance: "Node, Bun, and Deno speak Chrome DevTools Protocol (CDP) rather than DAP. Start a DAP bridge on loopback and use `debug connect 127.0.0.1:<port>`, or inspect via `node --inspect-brk` / `browser`.",
        });
    }

    if matches!(ext, Some("jar" | "class")) || matches!(file_name, "java" | "javaw") {
        return Err(AdapterError::UnsupportedRuntime {
            runtime: "JVM (JDWP)",
            guidance: "JVM runtimes speak JDWP rather than DAP. Start a DAP bridge (such as java-debug) on loopback and use `debug connect 127.0.0.1:<port>`, or use `jdb`.",
        });
    }

    Ok(())
}

/// Selects the adapter kind for `debug launch <program>`.
///
/// # Errors
///
/// Returns [`AdapterError`] if the explicit adapter is invalid or the target is
/// an unsupported runtime (Node/JS CDP, JVM JDWP).
pub fn select_adapter_for_launch(
    program: &str,
    explicit: Option<&str>,
) -> Result<AdapterKind, AdapterError> {
    if let Some(name) = explicit {
        return AdapterKind::parse_explicit(name);
    }

    let path = Path::new(program);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    if is_python_script(program) || is_python_executable(&file_name) {
        return Ok(AdapterKind::Debugpy);
    }

    check_unsupported_runtime(&file_name, ext.as_deref())?;

    if matches!(ext.as_deref(), Some("go")) {
        return Ok(AdapterKind::DelveDap);
    }

    Ok(default_native_adapter_kind())
}

/// Selects the adapter kind for one-shot `debug crash <program>`.
///
/// Routes Python executables and `.py`/`.pyw` scripts to the native debugger by
/// default so C/assembly extension `SIGSEGV` crashes capture full native state
/// while pure Python exceptions still report their full traceback on `stderr`
/// without requiring `debugpy`. Passing `--adapter debugpy` explicitly still
/// selects [`AdapterKind::Debugpy`].
///
/// # Errors
///
/// Returns [`AdapterError`] if the explicit adapter is invalid or the target is
/// an unsupported runtime (Node/JS CDP, JVM JDWP).
pub fn select_adapter_for_crash(
    program: &str,
    explicit: Option<&str>,
) -> Result<AdapterKind, AdapterError> {
    if let Some(name) = explicit {
        return AdapterKind::parse_explicit(name);
    }

    let path = Path::new(program);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    check_unsupported_runtime(&file_name, ext.as_deref())?;

    if matches!(ext.as_deref(), Some("go")) {
        return Ok(AdapterKind::DelveDap);
    }

    // Python executables (`python`, `python3`, `python3.x`), `.py`/`.pyw` scripts,
    // and native binaries all route to the native debugger by default.
    Ok(default_native_adapter_kind())
}

/// Selects the adapter kind for `debug attach --pid <pid>` given the target's process name.
///
/// # Errors
///
/// Returns [`AdapterError`] if the explicit adapter is invalid or the target
/// process belongs to an unsupported runtime.
pub fn select_adapter_for_attach(
    process_comm: Option<&str>,
    explicit: Option<&str>,
) -> Result<AdapterKind, AdapterError> {
    if let Some(name) = explicit {
        return AdapterKind::parse_explicit(name);
    }

    if let Some(comm) = process_comm {
        let base = Path::new(comm)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(comm)
            .to_ascii_lowercase();
        check_unsupported_runtime(&base, None)?;
        if is_python_executable(&base) {
            return Err(AdapterError::PythonAttachRequiresListener);
        }
    }

    Ok(default_native_adapter_kind())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GdbDapProbe {
    Supported { version: Option<String> },
    Unsupported { version: Option<String> },
}

async fn run_command_bounded(
    program: &Path,
    args: &[&str],
    timeout: Duration,
) -> Option<std::process::Output> {
    let child = async_process::Command::new(program)
        .args(args)
        .stdin(async_process::Stdio::null())
        .stdout(async_process::Stdio::piped())
        .stderr(async_process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let output_fut = async move { child.output().await.ok() };
    let timeout_fut = async {
        async_io::Timer::after(timeout).await;
        None
    };
    futures_lite::future::or(output_fut, timeout_fut).await
}

async fn probe_gdb_dap_support(gdb: &Path) -> GdbDapProbe {
    let mut parsed_version = None;
    if let Some(output) = run_command_bounded(gdb, &["--version"], GDB_PROBE_TIMEOUT).await
        && output.status.success()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        parsed_version = extract_gdb_version_token(&text).map(str::to_owned);
        if let Some(major) = parse_gdb_major_version(&text) {
            return if major >= MIN_GDB_DAP_MAJOR {
                GdbDapProbe::Supported {
                    version: parsed_version,
                }
            } else {
                GdbDapProbe::Unsupported {
                    version: parsed_version,
                }
            };
        }
    }

    if let Some(output) =
        run_command_bounded(gdb, &["-nx", "-nh", "--interpreter=dap"], GDB_PROBE_TIMEOUT).await
    {
        let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
        let stdout = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
        if !output.status.success()
            || stderr.contains("unrecognized")
            || stdout.contains("unrecognized")
        {
            return GdbDapProbe::Unsupported {
                version: parsed_version,
            };
        }
    }

    GdbDapProbe::Supported {
        version: parsed_version,
    }
}

/// Resolves the host-side native DAP debug adapter executable outside `heel`.
///
/// On macOS, `lldb-dap` is resolved via `PATH` first and then `xcrun -f lldb-dap`.
/// Verifies that host `gdb` supports `--interpreter=dap` (`gdb >= 14`) before returning
/// [`AdapterKind::GdbDap`].
///
/// # Errors
///
/// Returns [`AdapterError::MissingBinary`] when the requested adapter (and its
/// native fallback, when auto-selected) is not installed or lacks DAP support.
pub async fn resolve_native_adapter(
    kind: AdapterKind,
    allow_native_fallback: bool,
) -> Result<ResolvedNativeAdapter, AdapterError> {
    match kind {
        AdapterKind::LldbDap => {
            if let Some(path) = find_lldb_dap().await {
                return Ok(ResolvedNativeAdapter {
                    kind: AdapterKind::LldbDap,
                    program: path,
                    args: Vec::new(),
                });
            }
            if allow_native_fallback && let Some(gdb) = find_gdb().await {
                return match probe_gdb_dap_support(&gdb).await {
                    GdbDapProbe::Supported { .. } => Ok(ResolvedNativeAdapter {
                        kind: AdapterKind::GdbDap,
                        program: gdb,
                        args: vec!["--interpreter=dap".to_owned()],
                    }),
                    GdbDapProbe::Unsupported { version } => Err(AdapterError::MissingBinary(
                        unsupported_gdb_dap_message(&gdb, version.as_deref()),
                    )),
                };
            }
            Err(AdapterError::MissingBinary(missing_lldb_message()))
        }
        AdapterKind::GdbDap => {
            if let Some(gdb) = find_gdb().await {
                return match probe_gdb_dap_support(&gdb).await {
                    GdbDapProbe::Supported { .. } => Ok(ResolvedNativeAdapter {
                        kind: AdapterKind::GdbDap,
                        program: gdb,
                        args: vec!["--interpreter=dap".to_owned()],
                    }),
                    GdbDapProbe::Unsupported { version } => {
                        if allow_native_fallback && let Some(lldb) = find_lldb_dap().await {
                            return Ok(ResolvedNativeAdapter {
                                kind: AdapterKind::LldbDap,
                                program: lldb,
                                args: Vec::new(),
                            });
                        }
                        Err(AdapterError::MissingBinary(unsupported_gdb_dap_message(
                            &gdb,
                            version.as_deref(),
                        )))
                    }
                };
            }
            if allow_native_fallback && let Some(lldb) = find_lldb_dap().await {
                return Ok(ResolvedNativeAdapter {
                    kind: AdapterKind::LldbDap,
                    program: lldb,
                    args: Vec::new(),
                });
            }
            Err(AdapterError::MissingBinary(
                "gdb was not found on PATH; install gdb (>= 14 with DAP support) or pass --adapter lldb-dap".to_owned(),
            ))
        }
        AdapterKind::DelveDap => {
            if let Some(dlv) = blocking::unblock(|| which::which("dlv").ok()).await {
                return Ok(ResolvedNativeAdapter {
                    kind: AdapterKind::DelveDap,
                    program: dlv,
                    args: vec!["dap".to_owned()],
                });
            }
            Err(AdapterError::MissingBinary(
                "dlv (Delve) was not found on PATH; install with `go install github.com/go-delve/delve/cmd/dlv@latest`".to_owned(),
            ))
        }
        AdapterKind::Debugpy | AdapterKind::TcpDirect => Err(AdapterError::MissingBinary(
            "adapter kind does not use a native host stdio binary".to_owned(),
        )),
    }
}

/// Resolves the host-side debugger backend for one-shot `debug crash`.
///
/// Prefers native DAP (`lldb-dap`, `gdb >= 14 --interpreter=dap`, `dlv dap`),
/// falling back to [`ResolvedCrashAdapter::GdbBatch`] when `gdb` is present on
/// `PATH` but does not support `--interpreter=dap`.
///
/// # Errors
///
/// Returns [`AdapterError::MissingBinary`] when no suitable host debugger is installed.
pub async fn resolve_crash_adapter(
    kind: AdapterKind,
    allow_native_fallback: bool,
) -> Result<ResolvedCrashAdapter, AdapterError> {
    match kind {
        AdapterKind::LldbDap => {
            if let Some(path) = find_lldb_dap().await {
                return Ok(ResolvedCrashAdapter::Dap(ResolvedNativeAdapter {
                    kind: AdapterKind::LldbDap,
                    program: path,
                    args: Vec::new(),
                }));
            }
            if allow_native_fallback && let Some(gdb) = find_gdb().await {
                return Ok(match probe_gdb_dap_support(&gdb).await {
                    GdbDapProbe::Supported { .. } => {
                        ResolvedCrashAdapter::Dap(ResolvedNativeAdapter {
                            kind: AdapterKind::GdbDap,
                            program: gdb,
                            args: vec!["--interpreter=dap".to_owned()],
                        })
                    }
                    GdbDapProbe::Unsupported { version } => ResolvedCrashAdapter::GdbBatch {
                        program: gdb,
                        version,
                    },
                });
            }
            Err(AdapterError::MissingBinary(missing_lldb_message()))
        }
        AdapterKind::GdbDap => {
            if let Some(gdb) = find_gdb().await {
                return Ok(match probe_gdb_dap_support(&gdb).await {
                    GdbDapProbe::Supported { .. } => {
                        ResolvedCrashAdapter::Dap(ResolvedNativeAdapter {
                            kind: AdapterKind::GdbDap,
                            program: gdb,
                            args: vec!["--interpreter=dap".to_owned()],
                        })
                    }
                    GdbDapProbe::Unsupported { version } => ResolvedCrashAdapter::GdbBatch {
                        program: gdb,
                        version,
                    },
                });
            }
            if allow_native_fallback && let Some(lldb) = find_lldb_dap().await {
                return Ok(ResolvedCrashAdapter::Dap(ResolvedNativeAdapter {
                    kind: AdapterKind::LldbDap,
                    program: lldb,
                    args: Vec::new(),
                }));
            }
            Err(AdapterError::MissingBinary(
                "gdb was not found on PATH; install gdb or pass --adapter lldb-dap".to_owned(),
            ))
        }
        AdapterKind::DelveDap => resolve_native_adapter(AdapterKind::DelveDap, false)
            .await
            .map(ResolvedCrashAdapter::Dap),
        AdapterKind::Debugpy | AdapterKind::TcpDirect => Err(AdapterError::MissingBinary(
            "adapter kind does not use a native host binary".to_owned(),
        )),
    }
}

async fn find_gdb() -> Option<PathBuf> {
    blocking::unblock(|| which::which("gdb").ok()).await
}

async fn find_lldb_dap() -> Option<PathBuf> {
    if let Some(path) = blocking::unblock(|| which::which("lldb-dap").ok()).await {
        return Some(path);
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(output) = async_process::Command::new("xcrun")
            .args(["-f", "lldb-dap"])
            .output()
            .await
            && output.status.success()
        {
            let resolved = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !resolved.is_empty() {
                let candidate = PathBuf::from(resolved);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

const fn default_native_adapter_kind() -> AdapterKind {
    #[cfg(target_os = "macos")]
    {
        AdapterKind::LldbDap
    }
    #[cfg(not(target_os = "macos"))]
    {
        AdapterKind::LldbDap
    }
}

fn unsupported_gdb_dap_message(gdb: &Path, version: Option<&str>) -> String {
    let ver_suffix = version.map_or_else(String::new, |ver| format!(" ({ver})"));
    format!(
        "gdb at {}{ver_suffix} does not support --interpreter=dap (requires gdb >= {MIN_GDB_DAP_MAJOR}); install gdb >= {MIN_GDB_DAP_MAJOR} or lldb-dap, or use `debug crash` for one-shot crash snapshots",
        gdb.display()
    )
}

fn missing_lldb_message() -> String {
    #[cfg(target_os = "macos")]
    {
        "lldb-dap was not found on PATH or via `xcrun -f lldb-dap`; install Xcode or Xcode Command Line Tools (`xcode-select --install`)".to_owned()
    }
    #[cfg(not(target_os = "macos"))]
    {
        "neither lldb-dap nor gdb was found on PATH; install lldb (providing `lldb-dap`) or gdb (>= 14)".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_python_executables_consistently() {
        assert!(is_python_executable("python"));
        assert!(is_python_executable("Python"));
        assert!(is_python_executable("python3"));
        assert!(is_python_executable("PYTHON3"));
        assert!(is_python_executable("python3.10"));
        assert!(is_python_executable("python3.11"));
        assert!(is_python_executable("python3.12"));
        assert!(is_python_executable("/usr/bin/python3.10"));

        assert!(!is_python_executable("python2"));
        assert!(!is_python_executable("python3."));
        assert!(!is_python_executable("python3.10a"));
        assert!(!is_python_executable("python3-config"));
        assert!(!is_python_executable("python30"));
        assert!(!is_python_executable("script.py"));
        assert!(!is_python_executable(""));
    }

    #[test]
    fn parses_gdb_major_versions() {
        assert_eq!(
            parse_gdb_major_version(
                "GNU gdb (Ubuntu 12.1-0ubuntu1~22.04.2) 12.1\nCopyright (C) 2022 Free Software Foundation, Inc."
            ),
            Some(12)
        );
        assert_eq!(
            parse_gdb_major_version("GNU gdb (Debian 13.1-3) 13.1\n"),
            Some(13)
        );
        assert_eq!(parse_gdb_major_version("GNU gdb (GDB) 14.2"), Some(14));
        assert_eq!(
            parse_gdb_major_version("GNU gdb (GDB) 15.0.50.20240403-git"),
            Some(15)
        );
        assert_eq!(parse_gdb_major_version("not a debugger 14.2"), None);
        assert_eq!(parse_gdb_major_version("GNU gdb (GDB) unknown"), None);
        assert_eq!(parse_gdb_major_version(""), None);
    }

    #[test]
    fn rejects_unsupported_node_and_jvm_runtimes_with_guidance() {
        let node_err = select_adapter_for_launch("app.js", None).unwrap_err();
        assert!(matches!(
            node_err,
            AdapterError::UnsupportedRuntime {
                runtime: "Node/JavaScript (CDP)",
                ..
            }
        ));

        let jvm_err = select_adapter_for_launch("service.jar", None).unwrap_err();
        assert!(matches!(
            jvm_err,
            AdapterError::UnsupportedRuntime {
                runtime: "JVM (JDWP)",
                ..
            }
        ));

        let attach_node = select_adapter_for_attach(Some("node"), None).unwrap_err();
        assert!(matches!(
            attach_node,
            AdapterError::UnsupportedRuntime { .. }
        ));

        let attach_py = select_adapter_for_attach(Some("python3.13"), None).unwrap_err();
        assert!(matches!(
            attach_py,
            AdapterError::PythonAttachRequiresListener
        ));
    }

    #[test]
    fn selects_expected_adapters_for_supported_targets() {
        assert_eq!(
            select_adapter_for_launch("script.py", None).unwrap(),
            AdapterKind::Debugpy
        );
        assert_eq!(
            select_adapter_for_launch("/usr/bin/python3.10", None).unwrap(),
            AdapterKind::Debugpy
        );
        assert_eq!(
            select_adapter_for_launch("./target/debug/app", None).unwrap(),
            AdapterKind::LldbDap
        );
        assert_eq!(
            select_adapter_for_launch("./server", Some("dlv")).unwrap(),
            AdapterKind::DelveDap
        );
        assert_eq!(
            select_adapter_for_launch("./app", Some("gdb")).unwrap(),
            AdapterKind::GdbDap
        );
    }

    #[test]
    fn selects_native_first_adapters_for_crash() {
        assert_eq!(
            select_adapter_for_crash("python3", None).unwrap(),
            default_native_adapter_kind()
        );
        assert_eq!(
            select_adapter_for_crash("/usr/bin/python3.10", None).unwrap(),
            default_native_adapter_kind()
        );
        assert_eq!(
            select_adapter_for_crash("test.py", None).unwrap(),
            default_native_adapter_kind()
        );
        assert_eq!(
            select_adapter_for_crash("./app", None).unwrap(),
            default_native_adapter_kind()
        );
        assert_eq!(
            select_adapter_for_crash("main.go", None).unwrap(),
            AdapterKind::DelveDap
        );
        assert_eq!(
            select_adapter_for_crash("test.py", Some("debugpy")).unwrap(),
            AdapterKind::Debugpy
        );
        assert!(matches!(
            select_adapter_for_crash("node", None).unwrap_err(),
            AdapterError::UnsupportedRuntime {
                runtime: "Node/JavaScript (CDP)",
                ..
            }
        ));
        assert!(matches!(
            select_adapter_for_crash("java", None).unwrap_err(),
            AdapterError::UnsupportedRuntime {
                runtime: "JVM (JDWP)",
                ..
            }
        ));
    }
}
