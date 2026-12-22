//! Explicit `CLIProxyAPI` client-key import.

use std::path::Path;

#[cfg(unix)]
use async_fs::unix::OpenOptionsExt as _;
use futures_lite::io::AsyncReadExt;
use serde_json::Value;
use serde_saphyr::options::{DuplicateKeyPolicy, MergeKeyPolicy};

use crate::QuotioError;

/// Largest `CLIProxyAPI` configuration upstream accepts.
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// Largest credential-entry collection upstream accepts.
const MAX_CLIENT_KEYS: usize = 512;

/// Extract supported `CLIProxyAPI` client keys from YAML bytes.
///
/// Legacy configuration uses a root `api-keys` string list. Version-8
/// configuration uses `access.api-keys`. Version-8 root `api-keys` provider
/// credential groups are deliberately ignored, as is every management secret.
///
/// # Errors
/// Fails when the YAML does not parse or carries more client keys than
/// upstream accepts.
fn extract_client_keys(source: &[u8]) -> Result<Vec<String>, QuotioError> {
    // Match Quotio's CLIProxyAPI parse and alias replay limits. Do not
    // synthesize keys from YAML merges.
    let options = serde_saphyr::options! {
        duplicate_keys: DuplicateKeyPolicy::Error,
        merge_keys: MergeKeyPolicy::AsOrdinary,
        strict_booleans: true,
        with_snippet: false,
        budget: serde_saphyr::budget! {
            max_depth: 64, max_nodes: 32_768, max_events: 32_768,
            max_total_scalar_bytes: 2 * usize::try_from(MAX_CONFIG_BYTES).expect("one MiB fits usize"),
            max_aliases: 128, max_anchors: 128, max_documents: 1,
        },
        alias_limits: serde_saphyr::alias_limits! {
            max_total_replayed_events: 32_768, max_replay_stack_depth: 16,
        },
    };
    let root: Value = serde_saphyr::from_slice_with_options(source, options)
        .map_err(|_| QuotioError::InvalidOutput("invalid CLIProxyAPI YAML".to_owned()))?;
    let section = match root.get("config-version").map(Value::as_u64) {
        Some(None) => return Ok(Vec::new()),
        Some(Some(8..)) => root.get("access"),
        _ => Some(&root),
    };
    let Some(items) = section
        .and_then(|s| s.get("api-keys"))
        .and_then(Value::as_array)
    else {
        return Ok(Vec::new());
    };
    let keys: Vec<_> = items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .take(MAX_CLIENT_KEYS + 1)
        .map(str::to_owned)
        .collect();
    if keys.len() > MAX_CLIENT_KEYS {
        return Err(QuotioError::InvalidOutput(
            "CLIProxyAPI YAML has too many client keys".to_owned(),
        ));
    }
    Ok(keys)
}

/// Read client-key candidates from a `CLIProxyAPI` YAML file.
///
/// # Errors
/// Fails when the file is absent, unreadable, invalid, or has no supported
/// client-key entries.
pub async fn import_client_keys(path: &Path) -> Result<Vec<String>, QuotioError> {
    let mut options = async_fs::OpenOptions::new();
    options.read(true);
    // Opening a FIFO must not wait for a writer before we can check the file type.
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = options.open(path).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            QuotioError::ConfigMissing {
                path: path.to_path_buf(),
            }
        } else {
            QuotioError::ConfigRead {
                path: path.to_path_buf(),
            }
        }
    })?;
    let metadata = file.metadata().await.map_err(|_| QuotioError::ConfigRead {
        path: path.to_path_buf(),
    })?;
    if !metadata.is_file() {
        return Err(QuotioError::ConfigRead {
            path: path.to_path_buf(),
        });
    }
    let too_large = || QuotioError::ConfigTooLarge {
        path: path.to_path_buf(),
        max_bytes: MAX_CONFIG_BYTES,
    };
    if metadata.len() > MAX_CONFIG_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| QuotioError::ConfigRead {
            path: path.to_path_buf(),
        })?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(too_large());
    }
    let keys = blocking::unblock(move || extract_client_keys(&bytes))
        .await
        .map_err(|_| QuotioError::ConfigParse {
            path: path.to_path_buf(),
        })?;
    if keys.is_empty() {
        return Err(QuotioError::NoClientKeys {
            path: path.to_path_buf(),
        });
    }
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_root_string_list_is_imported() {
        let keys = extract_client_keys(b"api-keys:\n  - first\n  - second\n").unwrap();
        assert_eq!(keys, ["first", "second"]);
    }

    #[test]
    fn v8_access_keys_are_imported() {
        let keys = extract_client_keys(
            b"config-version: 8\naccess:\n  api-keys:\n    - client\napi-keys:\n  openrouter:\n    api-key: upstream\n",
        )
        .unwrap();
        assert_eq!(keys, ["client"]);
    }

    #[test]
    fn legacy_root_keys_survive_an_unrelated_access_section() {
        let keys = extract_client_keys(
            b"access:
  other: true
api-keys:
  - legacy-client
",
        )
        .unwrap();
        assert_eq!(keys, ["legacy-client"]);
    }

    #[test]
    fn v8_root_keys_are_ignored_even_when_they_are_strings() {
        let keys = extract_client_keys(
            b"config-version: 8
api-keys:
  - not-a-client-key
access:
  api-keys:
    - client
",
        )
        .unwrap();
        assert_eq!(keys, ["client"]);
    }

    #[test]
    fn v8_root_provider_groups_are_not_client_keys() {
        let keys = extract_client_keys(
            b"config-version: 8\napi-keys:\n  openrouter:\n    api-key: upstream\n",
        )
        .unwrap();
        assert_eq!(keys, Vec::<String>::new());
    }

    #[test]
    fn a_malformed_config_version_never_falls_back_to_root_keys() {
        let keys = extract_client_keys(
            b"config-version: eight
api-keys:
  - must-not-import
",
        )
        .unwrap();
        assert_eq!(keys, [] as [std::string::String; 0]);
    }

    #[test]
    fn management_secret_is_never_a_client_key() {
        let keys = extract_client_keys(
            b"remote-management:\n  secret-key: management-secret\napi-keys: []\n",
        )
        .unwrap();
        assert_eq!(keys, Vec::<String>::new());
    }

    #[test]
    fn too_many_client_keys_are_rejected() {
        let over_limit =
            serde_json::to_vec(&serde_json::json!({"api-keys": vec!["key"; MAX_CLIENT_KEYS + 1]}))
                .unwrap();
        let error = extract_client_keys(&over_limit).unwrap_err();
        assert!(matches!(error, QuotioError::InvalidOutput(_)));
        let at_limit =
            serde_json::to_vec(&serde_json::json!({"api-keys": vec!["key"; MAX_CLIENT_KEYS]}))
                .unwrap();
        assert_eq!(
            extract_client_keys(&at_limit).unwrap().len(),
            MAX_CLIENT_KEYS
        );
    }

    #[test]
    fn invalid_configs_never_quote_input() {
        for yaml in [
            "api-keys: [private-test-key",
            "api-keys: [private-test-key]\napi-keys: [other]",
            "api-keys: [private-test-key]\n---\napi-keys: []",
        ] {
            let error = extract_client_keys(yaml.as_bytes()).unwrap_err();
            assert!(!error.to_string().contains("private-test-key"));
        }
        assert!(extract_client_keys(b"api-keys: [\xff]").is_err());
    }

    #[test]
    fn aliases_obey_the_parse_budget() {
        assert_eq!(
            extract_client_keys(b"client: &client test-key\napi-keys: [*client]").unwrap(),
            ["test-key"]
        );
        let excessive = format!(
            "client: &client test-key\napi-keys: [{}]",
            vec!["*client"; 129].join(", ")
        );
        assert!(extract_client_keys(excessive.as_bytes()).is_err());
        let deep = format!(
            "other: {}0{}\napi-keys: [client]",
            "[".repeat(65),
            "]".repeat(65)
        );
        assert!(extract_client_keys(deep.as_bytes()).is_err());
        let nodes = serde_json::to_vec(
            &serde_json::json!({"other": vec![0; 32_769], "api-keys": ["client"]}),
        )
        .unwrap();
        assert!(extract_client_keys(&nodes).is_err());
    }

    #[test]
    fn merge_keys_do_not_create_client_credentials() {
        assert_eq!(
            extract_client_keys(b"provider: &provider {api-keys: [not-a-client]}\n<<: *provider")
                .unwrap(),
            [] as [std::string::String; 0]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_pipe_without_a_writer_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        assert!(
            async_process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .await
                .unwrap()
                .success()
        );
        let result = futures_lite::future::race(import_client_keys(&path), async {
            async_io::Timer::after(std::time::Duration::from_secs(2)).await;
            panic!("opening a pipe waited for a writer");
        })
        .await;
        assert!(matches!(result, Err(QuotioError::ConfigRead { .. })));
    }

    #[tokio::test]
    async fn oversized_config_is_rejected_before_full_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let len = usize::try_from(MAX_CONFIG_BYTES).expect("one MiB fits usize") + 1;
        std::fs::write(&path, vec![b'x'; len]).unwrap();
        let error = import_client_keys(&path).await.unwrap_err();
        assert!(matches!(error, QuotioError::ConfigTooLarge { .. }));
    }
}
