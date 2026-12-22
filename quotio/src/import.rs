//! Explicit `CLIProxyAPI` client-key import.

use std::path::Path;

use serde_yml::Value;

use crate::QuotioError;

/// Extract supported `CLIProxyAPI` client keys from YAML text.
///
/// Legacy configuration uses a root `api-keys` string list. Version-8
/// configuration uses `access.api-keys`. Version-8 root `api-keys` provider
/// credential groups are deliberately ignored, as is every management secret.
///
/// # Errors
/// Fails when the YAML does not parse.
pub fn extract_client_keys(source: &str) -> Result<Vec<String>, QuotioError> {
    let value: Value = serde_yml::from_str(source).map_err(|error| {
        QuotioError::InvalidOutput(format!("invalid CLIProxyAPI YAML: {error}"))
    })?;
    Ok(extract_client_keys_from_value(&value))
}

fn extract_client_keys_from_value(value: &Value) -> Vec<String> {
    let Some(root) = value.as_mapping() else {
        return Vec::new();
    };
    if let Some(version) = mapping_get(root, "config-version") {
        let Some(version) = version.as_u64() else {
            return Vec::new();
        };
        if version >= 8 {
            return mapping_get(root, "access")
                .and_then(Value::as_mapping)
                .map_or_else(Vec::new, |access| {
                    string_list(mapping_get(access, "api-keys"))
                });
        }
    }
    string_list(mapping_get(root, "api-keys"))
}

fn mapping_get<'a>(mapping: &'a serde_yml::Mapping, key: &str) -> Option<&'a Value> {
    mapping.get(key)
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_sequence)
        .map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_string)
                })
                .collect()
        })
}

/// Read client-key candidates from a `CLIProxyAPI` YAML file.
///
/// # Errors
/// Fails when the file is absent, unreadable, invalid, or has no supported
/// client-key entries.
pub async fn import_client_keys(path: &Path) -> Result<Vec<String>, QuotioError> {
    if async_fs::metadata(path).await.is_err() {
        return Err(QuotioError::ConfigMissing {
            path: path.to_path_buf(),
        });
    }
    let source = async_fs::read_to_string(path)
        .await
        .map_err(|_| QuotioError::ConfigRead {
            path: path.to_path_buf(),
        })?;
    let keys = extract_client_keys(&source).map_err(|_| QuotioError::ConfigParse {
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
        let keys = extract_client_keys("api-keys:\n  - first\n  - second\n").unwrap();
        assert_eq!(keys, ["first", "second"]);
    }

    #[test]
    fn v8_access_keys_are_imported() {
        let keys = extract_client_keys(
            "config-version: 8\naccess:\n  api-keys:\n    - client\napi-keys:\n  openrouter:\n    api-key: upstream\n",
        )
        .unwrap();
        assert_eq!(keys, ["client"]);
    }

    #[test]
    fn legacy_root_keys_survive_an_unrelated_access_section() {
        let keys = extract_client_keys(
            "access:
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
            "config-version: 8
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
            "config-version: 8\napi-keys:\n  openrouter:\n    api-key: upstream\n",
        )
        .unwrap();
        assert_eq!(keys, Vec::<String>::new());
    }

    #[test]
    fn a_malformed_config_version_never_falls_back_to_root_keys() {
        let keys = extract_client_keys(
            "config-version: eight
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
            "remote-management:\n  secret-key: management-secret\napi-keys: []\n",
        )
        .unwrap();
        assert_eq!(keys, Vec::<String>::new());
    }
}
