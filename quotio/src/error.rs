//! Error type of the Quotio boundary.

use std::path::PathBuf;
use std::time::Duration;

/// Errors of helper discovery, validation, collection and key import.
#[derive(Debug, thiserror::Error)]
pub enum QuotioError {
    /// Quotio.app's helper integration is macOS-only.
    #[error("Quotio.app helper integration is only available on macOS")]
    UnsupportedPlatform,
    /// No home directory was available for the standard Applications paths.
    #[error("home directory not found")]
    HomeUnavailable,
    /// No Quotio app was found in the standard locations.
    #[error("Quotio.app was not found in /Applications or ~/Applications")]
    AppNotFound,
    /// The selected app does not contain the helper newer Quotio versions carry.
    #[error("{} does not contain Contents/Helpers/quotio-cli; upgrade Quotio.app", app_path.display())]
    HelperNotFound {
        /// App bundle that was inspected.
        app_path: PathBuf,
    },
    /// More than one standard app candidate contains a helper.
    #[error("multiple Quotio apps contain quotio-cli; set [quotio].app_path to one of: {}", paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", "))]
    AmbiguousHelpers {
        /// App bundle paths containing a helper.
        paths: Vec<PathBuf>,
    },
    /// The helper is not the signed Quotio helper May accepts.
    #[error("{} is not a valid official Quotio helper: {reason}", path.display())]
    InvalidHelperSignature {
        /// Helper path.
        path: PathBuf,
        /// Validation failure.
        reason: String,
    },
    /// A helper process could not be spawned or read.
    #[error("failed to run quotio helper: {0}")]
    Process(String),
    /// The helper did not finish within its deadline.
    #[error("quotio helper timed out after {}", humantime::format_duration(*timeout))]
    Timeout {
        /// Deadline that expired.
        timeout: Duration,
    },
    /// The helper printed output that is not valid JSON.
    #[error("quotio helper produced invalid output: {0}")]
    InvalidOutput(String),
    /// The helper printed a schema other than schema-2.
    #[error("unsupported quotio schema version {version}; schema 2 is required")]
    UnsupportedSchema {
        /// Schema version the helper printed, or zero when absent/invalid.
        version: u64,
    },
    /// The helper exited unsuccessfully.
    #[error("quotio helper exited with code {exit_code}: {detail}")]
    CommandFailed {
        /// Process exit code, or -1 when terminated by a signal.
        exit_code: i32,
        /// Sanitized stderr detail.
        detail: String,
    },
    /// The `CLIProxyAPI` YAML does not exist.
    #[error("CLIProxyAPI config {} does not exist", path.display())]
    ConfigMissing {
        /// Config path that was read.
        path: PathBuf,
    },
    /// The `CLIProxyAPI` YAML could not be read.
    #[error("failed to read CLIProxyAPI config {}", path.display())]
    ConfigRead {
        /// Config path that was read.
        path: PathBuf,
    },
    /// The `CLIProxyAPI` YAML exceeds the size the integration accepts.
    #[error("CLIProxyAPI config {} exceeds {} bytes", path.display(), max_bytes)]
    ConfigTooLarge {
        /// Config path that was read.
        path: PathBuf,
        /// Maximum accepted size in bytes.
        max_bytes: u64,
    },
    /// The `CLIProxyAPI` YAML could not be parsed.
    #[error("failed to parse CLIProxyAPI config {}", path.display())]
    ConfigParse {
        /// Config path that was parsed.
        path: PathBuf,
    },
    /// The YAML has no usable client API keys in its supported layout.
    #[error("CLIProxyAPI config {} contains no client API keys", path.display())]
    NoClientKeys {
        /// Config path that was parsed.
        path: PathBuf,
    },
    /// Every candidate client key was rejected by the proxy.
    #[error("no CLIProxyAPI client key was accepted by the local model endpoint: {0}")]
    KeyRejected(String),
}
