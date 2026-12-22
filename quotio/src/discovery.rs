//! Quotio.app and helper discovery.

use std::path::{Path, PathBuf};

use may_config::config::QuotioConfig;

use crate::{QuotioError, safe_display_text};

const HELPER_RELATIVE_PATH: &str = "Contents/Helpers/quotio-cli";
const INFO_PLIST_RELATIVE_PATH: &str = "Contents/Info.plist";

/// The helper inside one Quotio.app bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotioHelper {
    /// App bundle path.
    pub app_path: PathBuf,
    /// Absolute path of `Contents/Helpers/quotio-cli`.
    pub helper_path: PathBuf,
    /// `CFBundleShortVersionString` when the bundle declares it.
    pub app_version: Option<String>,
}

/// The default `CLIProxyAPI` YAML path Quotio.app uses on macOS.
#[must_use]
pub fn default_cli_proxy_config_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| {
        home.join("Library")
            .join("Application Support")
            .join("Quotio")
            .join("config.yaml")
    })
}

/// Resolve the one Quotio.app helper this machine makes available.
///
/// # Errors
/// Fails on a non-macOS host, when no candidate contains a helper, when an
/// explicit `[quotio].app_path` has no helper, or when multiple standard apps
/// contain one and the operator has not chosen one.
pub async fn resolve_helper(config: &QuotioConfig) -> Result<QuotioHelper, QuotioError> {
    if !cfg!(target_os = "macos") {
        return Err(QuotioError::UnsupportedPlatform);
    }

    let config = config.clone();
    blocking::unblock(move || resolve_helper_sync(&config)).await
}

fn resolve_helper_sync(config: &QuotioConfig) -> Result<QuotioHelper, QuotioError> {
    if let Some(app_path) = &config.app_path {
        return helper_in_app(app_path.clone()).ok_or_else(|| QuotioError::HelperNotFound {
            app_path: app_path.clone(),
        });
    }

    let home = dirs::home_dir().ok_or(QuotioError::HomeUnavailable)?;
    resolve_from_candidates(vec![
        PathBuf::from("/Applications/Quotio.app"),
        PathBuf::from("/Applications/Quotio Beta.app"),
        home.join("Applications/Quotio.app"),
        home.join("Applications/Quotio Beta.app"),
    ])
}

fn resolve_from_candidates(candidates: Vec<PathBuf>) -> Result<QuotioHelper, QuotioError> {
    let helpers = candidates
        .iter()
        .filter_map(|path| helper_in_app(path.clone()))
        .collect::<Vec<_>>();
    match helpers.as_slice() {
        [] => candidates
            .into_iter()
            .find(|path| path.is_dir())
            .map_or(Err(QuotioError::AppNotFound), |app_path| {
                Err(QuotioError::HelperNotFound { app_path })
            }),
        [helper] => Ok(helper.clone()),
        _ => Err(QuotioError::AmbiguousHelpers {
            paths: helpers.into_iter().map(|helper| helper.app_path).collect(),
        }),
    }
}

fn helper_in_app(app_path: PathBuf) -> Option<QuotioHelper> {
    let helper_path = app_path.join(HELPER_RELATIVE_PATH);
    if !helper_path.is_file() {
        return None;
    }
    let app_version = read_app_version(&app_path);
    Some(QuotioHelper {
        app_path,
        helper_path,
        app_version,
    })
}

fn read_app_version(app_path: &Path) -> Option<String> {
    let plist = plist::Value::from_file(app_path.join(INFO_PLIST_RELATIVE_PATH)).ok()?;
    plist
        .as_dictionary()?
        .get("CFBundleShortVersionString")?
        .as_string()
        .map(safe_display_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_app(root: &Path, name: &str, with_helper: bool) -> PathBuf {
        let app = root.join(name);
        std::fs::create_dir_all(&app).unwrap();
        if with_helper {
            let helper = app.join(HELPER_RELATIVE_PATH);
            std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
            std::fs::write(helper, b"helper").unwrap();
        }
        app
    }

    #[test]
    fn one_beta_helper_is_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let beta = make_app(dir.path(), "Quotio Beta.app", true);
        let resolved =
            resolve_from_candidates(vec![dir.path().join("Quotio.app"), beta.clone()]).unwrap();
        assert_eq!(resolved.app_path, beta);
    }

    #[test]
    fn multiple_helpers_require_an_explicit_app_path() {
        let dir = tempfile::tempdir().unwrap();
        let stable = make_app(dir.path(), "Quotio.app", true);
        let beta = make_app(dir.path(), "Quotio Beta.app", true);
        let error = resolve_from_candidates(vec![stable.clone(), beta.clone()]).unwrap_err();
        assert!(matches!(
            error,
            QuotioError::AmbiguousHelpers { paths } if paths == vec![stable, beta]
        ));
    }

    #[test]
    fn an_app_without_helper_is_not_confused_with_no_app() {
        let dir = tempfile::tempdir().unwrap();
        let stable = make_app(dir.path(), "Quotio.app", false);
        let error = resolve_from_candidates(vec![stable.clone()]).unwrap_err();
        assert!(matches!(
            error,
            QuotioError::HelperNotFound { app_path } if app_path == stable
        ));
    }

    #[test]
    fn no_candidate_app_is_app_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let error = resolve_from_candidates(vec![
            dir.path().join("Quotio.app"),
            dir.path().join("Quotio Beta.app"),
        ])
        .unwrap_err();
        assert!(matches!(error, QuotioError::AppNotFound));
    }

    #[test]
    fn a_user_applications_candidate_is_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let user_app = make_app(
            &dir.path().join("home").join("Applications"),
            "Quotio Beta.app",
            true,
        );
        let resolved = resolve_from_candidates(vec![
            dir.path().join("Quotio.app"),
            dir.path().join("Quotio Beta.app"),
            user_app.clone(),
        ])
        .unwrap();
        assert_eq!(resolved.app_path, user_app);
    }

    #[test]
    fn explicit_app_without_helper_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Quotio.app");
        std::fs::create_dir_all(&app).unwrap();
        let error = resolve_helper_sync(&QuotioConfig {
            app_path: Some(app.clone()),
            ..QuotioConfig::default()
        })
        .unwrap_err();
        assert!(matches!(
            error,
            QuotioError::HelperNotFound { app_path } if app_path == app
        ));
    }

    #[test]
    fn explicit_app_helper_and_version_are_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Quotio.app");
        let helper = app.join(HELPER_RELATIVE_PATH);
        std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
        std::fs::write(&helper, b"helper").unwrap();
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        std::fs::write(
            app.join(INFO_PLIST_RELATIVE_PATH),
            br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>1.0.0-beta.11</string></dict></plist>"#,
        )
        .unwrap();

        let resolved = resolve_helper_sync(&QuotioConfig {
            app_path: Some(app.clone()),
            ..QuotioConfig::default()
        })
        .unwrap();
        assert_eq!(resolved.app_path, app);
        assert_eq!(resolved.helper_path, helper);
        assert_eq!(resolved.app_version.as_deref(), Some("1.0.0-beta.11"));
    }
}
