//! Official Quotio helper signature validation.

use std::path::Path;

use crate::QuotioError;

#[cfg(target_os = "macos")]
const QUOTIO_REQUIREMENT: &str = concat!(
    "identifier \"dev.quotio.cli\" ",
    "and anchor apple generic ",
    "and certificate leaf[subject.OU] = \"C48F8UHK3M\""
);

/// Verify that `path` is the official Quotio helper before any execution.
///
/// # Errors
/// Fails when the code is missing, unsigned, signed by another identity, or
/// the host is not macOS.
pub async fn verify_helper_signature(path: &Path) -> Result<(), QuotioError> {
    if !cfg!(target_os = "macos") {
        return Err(QuotioError::UnsupportedPlatform);
    }
    let path = path.to_path_buf();
    blocking::unblock(move || verify_helper_signature_sync(&path)).await
}

#[cfg(target_os = "macos")]
fn verify_helper_signature_sync(path: &Path) -> Result<(), QuotioError> {
    use security_framework::os::macos::code_signing::{Flags, SecRequirement, SecStaticCode};

    let invalid = |reason: String| QuotioError::InvalidHelperSignature {
        path: path.to_path_buf(),
        reason,
    };
    let url = core_foundation::url::CFURL::from_path(path, false)
        .ok_or_else(|| invalid("path is not a valid file URL".to_string()))?;
    let code =
        SecStaticCode::from_path(&url, Flags::NONE).map_err(|error| invalid(error.to_string()))?;
    let requirement = QUOTIO_REQUIREMENT
        .parse::<SecRequirement>()
        .map_err(|error| invalid(error.to_string()))?;
    let flags = Flags::CHECK_ALL_ARCHITECTURES | Flags::STRICT_VALIDATE | Flags::NO_NETWORK_ACCESS;
    code.check_validity(flags, &requirement)
        .map_err(|error| invalid(error.to_string()))
}

#[cfg(not(target_os = "macos"))]
const fn verify_helper_signature_sync(_path: &Path) -> Result<(), QuotioError> {
    Err(QuotioError::UnsupportedPlatform)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::path::Path;

    use super::*;

    #[tokio::test]
    async fn apple_binary_with_the_wrong_identity_is_rejected() {
        let error = verify_helper_signature(Path::new("/bin/false"))
            .await
            .unwrap_err();
        assert!(matches!(error, QuotioError::InvalidHelperSignature { .. }));
    }
}
