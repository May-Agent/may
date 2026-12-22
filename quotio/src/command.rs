//! Child-process execution and schema validation of the Quotio helper.

use std::path::Path;
use std::time::Duration;

use futures_util::{StreamExt as _, stream};
use may_protocol::quotio::{QuotioCollectionStatus, QuotioUsageReport};
use serde::Deserialize;
use zenwave::header::AUTHORIZATION;
use zenwave::{Client as _, ResponseExt as _};

use crate::schema::decode_snapshot;
use crate::{QuotioError, safe_display_text};

const KEY_VALIDATION_TIMEOUT: Duration = Duration::from_secs(15);
/// Client-key candidates validated against the local proxy at once.
const KEY_VALIDATION_CONCURRENCY: usize = 8;

/// Return the helper's version string as `--version` prints it.
///
/// # Errors
/// Fails when the process cannot run, times out, exits unsuccessfully, or
/// prints no version line.
pub async fn version(helper_path: &Path, timeout: Duration) -> Result<String, QuotioError> {
    let output = run(helper_path, ["--version"], timeout).await?;
    if !output.status.success() {
        return Err(command_failed(&output));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let version = stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| QuotioError::InvalidOutput("empty --version output".to_string()))?;
    Ok(safe_display_text(version))
}

/// Run the helper's offline mock-provider schema probe.
///
/// The probe explicitly bypasses saved accounts, so it neither opens the
/// protected account vault nor contacts a real provider.
///
/// # Errors
/// Fails when the process cannot run, times out, exits unsuccessfully, or its
/// output is not schema-2.
pub async fn probe_schema2(helper_path: &Path, timeout: Duration) -> Result<(), QuotioError> {
    let output = run(
        helper_path,
        [
            "usage",
            "--provider",
            "mock",
            "--no-saved-accounts",
            "--format",
            "json",
        ],
        timeout,
    )
    .await?;
    if !output.status.success() {
        return Err(command_failed(&output));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    decode_snapshot(&stdout).map(|_| ())
}

/// Collect one quota snapshot through the helper.
///
/// # Errors
/// Fails when the process cannot run, times out, has a runtime/config failure,
/// or emits invalid/non-schema-2 output. Exit 1 is not an error when stdout is
/// valid schema-2: it is a partial snapshot by the helper's contract.
pub async fn collect_usage(
    helper_path: &Path,
    cli_proxy_config: Option<&Path>,
    timeout: Duration,
) -> Result<QuotioUsageReport, QuotioError> {
    let mut args = vec![
        std::ffi::OsString::from("usage"),
        std::ffi::OsString::from("--format"),
        std::ffi::OsString::from("json"),
    ];
    if let Some(path) = cli_proxy_config {
        args.push(std::ffi::OsString::from("--cli-proxy-config"));
        args.push(path.as_os_str().to_os_string());
    }
    let output = run(
        helper_path,
        args.iter().map(std::ffi::OsString::as_os_str),
        timeout,
    )
    .await?;
    let code = output.status.code().unwrap_or(-1);
    if !matches!(code, 0 | 1) {
        return Err(command_failed(&output));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let snapshot = decode_snapshot(&stdout)?;
    let status = if code == 0 {
        QuotioCollectionStatus::Available
    } else {
        QuotioCollectionStatus::Partial
    };
    Ok(QuotioUsageReport {
        status,
        detail: (code == 1).then(|| stderr_detail(&output.stderr)).flatten(),
        snapshot: Some(snapshot),
    })
}

/// Validate a `CLIProxyAPI` client key against the OpenAI-compatible model list.
///
/// Returns the number of models the endpoint exposes. The key is never put in
/// an error, log or return value beyond the caller's own copy.
///
/// # Errors
/// Fails when the endpoint cannot be reached, rejects the key, times out, or
/// returns an invalid model-list shape.
async fn validate_client_key(base_url: &str, api_key: &str) -> Result<usize, String> {
    #[derive(Debug, Deserialize)]
    struct ModelList {
        data: Vec<serde_json::Value>,
    }

    let endpoint = format!("{}/models", base_url.trim_end_matches('/'));
    let mut backend = zenwave::client().disable_redirect();
    let response: ModelList = bounded(KEY_VALIDATION_TIMEOUT, async {
        let request = backend
            .get(&endpoint)
            .map_err(|error| error.to_string())?
            .header(AUTHORIZATION.as_str(), format!("Bearer {api_key}"))
            .map_err(|_| "invalid authorization header".to_string())?;
        let response = request.await.map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("endpoint answered {}", response.status()));
        }
        response
            .into_json::<ModelList>()
            .await
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|timeout| {
        format!(
            "model endpoint timed out after {}",
            humantime::format_duration(timeout)
        )
    })??;
    Ok(response.data.len())
}

/// Validate client-key candidates up to eight concurrently and return an
/// accepted key with the number of models it exposes as soon as one
/// validation succeeds.
///
/// # Errors
/// Fails when every candidate is rejected, the endpoint cannot be reached, or
/// validation times out. Candidate keys never appear in the error.
pub async fn validate_client_key_candidates(
    base_url: &str,
    candidates: Vec<String>,
) -> Result<(String, usize), QuotioError> {
    let mut validations = stream::iter(candidates.into_iter().map(|api_key| async move {
        let result = validate_client_key(base_url, &api_key).await;
        (api_key, result)
    }))
    .buffer_unordered(KEY_VALIDATION_CONCURRENCY);
    let mut last_error = "no candidate keys".to_string();
    while let Some((api_key, result)) = validations.next().await {
        match result {
            Ok(model_count) => return Ok((api_key, model_count)),
            Err(error) => last_error = error,
        }
    }
    Err(QuotioError::KeyRejected(last_error))
}

async fn run<I, S>(
    program: &Path,
    args: I,
    timeout: Duration,
) -> Result<std::process::Output, QuotioError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut command = async_process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = command
        .spawn()
        .map_err(|error| QuotioError::Process(error.to_string()))?;
    bounded(timeout, child.output())
        .await
        .map_err(|timeout| QuotioError::Timeout { timeout })?
        .map_err(|error| QuotioError::Process(error.to_string()))
}

/// Return `fut`'s output, or `timeout` when it has not finished in time.
async fn bounded<T>(
    timeout: Duration,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, Duration> {
    enum Out<T> {
        Value(T),
        Timeout,
    }
    match futures_lite::future::race(async { Out::Value(fut.await) }, async {
        async_io::Timer::after(timeout).await;
        Out::Timeout
    })
    .await
    {
        Out::Value(value) => Ok(value),
        Out::Timeout => Err(timeout),
    }
}

fn command_failed(output: &std::process::Output) -> QuotioError {
    QuotioError::CommandFailed {
        exit_code: output.status.code().unwrap_or(-1),
        detail: stderr_detail(&output.stderr).unwrap_or_else(|| "no diagnostic output".to_string()),
    }
}

fn stderr_detail(stderr: &[u8]) -> Option<String> {
    let detail = sanitized_stderr(stderr);
    (!detail.is_empty()).then_some(detail)
}

/// Redact common credential shapes before helper diagnostics are truncated.
fn redact_secret_shapes(text: &str) -> String {
    let bearer = regex::Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._~+/=-]{8,}")
        .expect("fixed bearer redaction expression compiles");
    let assignment = regex::Regex::new(
        r#"(?i)((?:api[-_]?key|access[-_]?token|secret[-_]?key|token|secret)\s*[:=]\s*[\"']?)[^\s\"',]{8,}"#,
    )
    .expect("fixed credential-assignment redaction expression compiles");
    let provider_key = regex::Regex::new(
        r"\b(?:sk|ghp|gho|ghu|ghs|ghr|xoxb|xoxp|xoxa|xoxr|xoxs)[-_][A-Za-z0-9_-]{8,}\b|\bgithub_pat_[A-Za-z0-9_]{20,}\b|\bAIza[0-9A-Za-z_-]{20,}\b",
    )
    .expect("fixed provider-key redaction expression compiles");
    let text = bearer.replace_all(text, "$1[redacted]");
    let text = assignment.replace_all(&text, "$1[redacted]");
    provider_key.replace_all(&text, "[redacted]").into_owned()
}

fn sanitized_stderr(stderr: &[u8]) -> String {
    const LIMIT: usize = 300;
    let text = String::from_utf8_lossy(stderr);
    let collapsed = redact_secret_shapes(&safe_display_text(&text))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.len() <= LIMIT {
        collapsed
    } else {
        let mut truncated = collapsed.chars().take(LIMIT).collect::<String>();
        truncated.push('…');
        truncated
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;
    use std::os::unix::fs::PermissionsExt;

    use may_protocol::quotio::QuotioCollectionStatus;

    use super::*;

    const MAX_REQUEST_HEAD_BYTES: usize = 8192;

    const VALID_SNAPSHOT: &str = r#"{
      "schema_version": 2,
      "host": {"id":"test-host","platform":"macos","api_versions":[2],"capabilities":{}},
      "revision": 1,
      "generated_at": "2026-01-01T00:00:00Z",
      "accounts": [],
      "usage": []
    }"#;

    fn write_fake(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quotio-cli");
        std::fs::write(&path, body).unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).unwrap();
        (dir, path)
    }

    fn script(stdout: &str, exit_code: i32) -> String {
        format!(
            "#!/bin/sh\nprintf '%s' '{}' \nexit {exit_code}\n",
            stdout.replace('\\', "\\\\").replace('\'', "'\\''")
        )
    }

    fn read_request_head(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut chunk = [0; 1024];
        while !bytes.ends_with(b"\r\n\r\n") {
            let count = stream.read(&mut chunk).unwrap();
            assert!(count > 0, "client closed the validation request");
            bytes.extend_from_slice(&chunk[..count]);
            assert!(bytes.len() <= MAX_REQUEST_HEAD_BYTES);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[tokio::test]
    async fn candidate_validation_probes_in_parallel() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (finished, wait) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let mut probes = listener
                .incoming()
                .take(2)
                .map(|stream| {
                    let mut stream = stream.unwrap();
                    let head = read_request_head(&mut stream).to_ascii_lowercase();
                    (head, stream)
                })
                .collect::<Vec<_>>();
            assert!(
                probes
                    .iter()
                    .any(|(head, _)| head.contains("authorization: bearer invalid-candidate"))
            );
            let (_, accepted) = probes
                .iter_mut()
                .find(|(head, _)| head.contains("authorization: bearer valid-candidate"))
                .unwrap();
            let body = r#"{"data":[{"id":"model"}]}"#;
            write!(
                accepted,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            // Keep the first candidate pending. Ordered validation would never yield the second.
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        let base_url = format!("http://127.0.0.1:{port}/v1");
        let result = bounded(
            Duration::from_secs(2),
            validate_client_key_candidates(
                &base_url,
                vec![
                    "invalid-candidate".to_string(),
                    "valid-candidate".to_string(),
                ],
            ),
        )
        .await
        .expect("candidate validation overlapped within the test deadline")
        .unwrap();
        assert_eq!(result, ("valid-candidate".to_string(), 1));
        finished.send(()).unwrap();
        server.join().unwrap();
    }

    #[tokio::test]
    async fn candidate_errors_do_not_repeat_or_expose_keys() {
        for (keys, expected) in [
            (Vec::new(), "no candidate keys"),
            (
                vec!["first\nkey".to_owned(), "second\nkey".to_owned()],
                "invalid authorization header",
            ),
        ] {
            let error = validate_client_key_candidates("http://127.0.0.1:8317/v1", keys)
                .await
                .unwrap_err();
            assert!(matches!(error, QuotioError::KeyRejected(detail) if detail == expected));
        }
    }

    #[tokio::test]
    async fn exit_zero_is_available_snapshot() {
        let (_dir, path) = write_fake(&script(VALID_SNAPSHOT, 0));
        let report = collect_usage(&path, None, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(report.status, QuotioCollectionStatus::Available);
        assert_eq!(report.snapshot.unwrap().host_id, "test-host");
    }

    #[tokio::test]
    async fn exit_one_with_valid_stdout_is_partial_snapshot() {
        let (_dir, path) = write_fake(&script(VALID_SNAPSHOT, 1));
        let report = collect_usage(&path, None, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(report.status, QuotioCollectionStatus::Partial);
        assert!(report.snapshot.is_some());
        assert_eq!(report.detail, None);
    }

    #[tokio::test]
    async fn exit_two_is_typed_failure() {
        let (_dir, path) = write_fake("#!/bin/sh\necho config-error >&2\nexit 2\n");
        let error = collect_usage(&path, None, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            QuotioError::CommandFailed { exit_code: 2, .. }
        ));
    }

    #[tokio::test]
    async fn invalid_json_is_typed_invalid_output() {
        let (_dir, path) = write_fake(&script("not json", 0));
        let error = collect_usage(&path, None, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(matches!(error, QuotioError::InvalidOutput(_)));
    }

    #[tokio::test]
    async fn schema_one_is_rejected() {
        let schema_one = VALID_SNAPSHOT.replace("\"schema_version\": 2", "\"schema_version\": 1");
        let (_dir, path) = write_fake(&script(&schema_one, 0));
        let error = collect_usage(&path, None, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            QuotioError::UnsupportedSchema { version: 1 }
        ));
    }

    #[tokio::test]
    async fn timeout_is_typed_and_kills_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let script = format!(
            "#!/bin/sh\nprintf '%s' $$ > '{}'\nexec sleep 30\n",
            pid_path.display()
        );
        let (_script_dir, path) = write_fake(&script);
        let error = collect_usage(&path, None, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(matches!(error, QuotioError::Timeout { .. }));
        let pid = std::fs::read_to_string(&pid_path).unwrap();
        let mut alive = true;
        for _ in 0..50 {
            alive = std::process::Command::new("/bin/kill")
                .args(["-0", pid.trim()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            if !alive {
                break;
            }
            async_io::Timer::after(Duration::from_millis(20)).await;
        }
        assert!(!alive, "timed-out helper process survived");
    }

    #[test]
    fn stderr_diagnostics_redact_common_secret_shapes() {
        let sanitized = sanitized_stderr(
            b"Bearer sk-or-v1-abcdefgh123456 api_key=supersecretvalue token: anothersecretvalue \x1b[2J\xe2\x80\xae",
        );
        assert!(!sanitized.contains("abcdefgh123456"));
        assert!(!sanitized.contains("supersecretvalue"));
        assert!(!sanitized.contains("anothersecretvalue"));
        assert!(sanitized.contains("[redacted]"));
        assert!(!sanitized.contains('\x1b'));
        assert!(!sanitized_stderr(b"ghp_1234567890abcdef").contains("1234567890abcdef"));
        assert!(
            !sanitized_stderr(b"github_pat_1234567890abcdefghij").contains("1234567890abcdefghij")
        );
        assert!(!sanitized.contains("\u{202e}"));
    }

    #[tokio::test]
    async fn cli_proxy_config_is_passed_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        let args_path = dir.path().join("args");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s' '{}' \nexit 0\n",
            args_path.display(),
            VALID_SNAPSHOT.replace('\\', "\\\\").replace('\'', "'\\''")
        );
        let (_script_dir, path) = write_fake(&script);
        let config = dir.path().join("config.yaml");
        collect_usage(&path, Some(&config), Duration::from_secs(2))
            .await
            .unwrap();
        let args = std::fs::read_to_string(args_path).unwrap();
        assert!(args.contains("--cli-proxy-config"));
        assert!(args.contains(config.to_string_lossy().as_ref()));
    }
}
