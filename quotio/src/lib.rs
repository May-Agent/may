#![cfg_attr(test, allow(clippy::disallowed_methods))]
//! May's boundary to the `quotio` helper Quotio.app owns.
//!
//! May deliberately does not install, copy, thin, re-sign or otherwise manage
//! the helper. It resolves `Contents/Helpers/quotio-cli` inside Quotio.app,
//! verifies the official signature in place, then executes that absolute path
//! for quota collection. `CLIProxyAPI` keys are copied into May's configuration
//! only inside the explicit `/login quotio` flow.

mod command;
mod discovery;
mod error;
mod import;
mod schema;
mod signature;

pub use command::{collect_usage, probe_schema2, validate_client_key, version};
pub use discovery::{QuotioHelper, default_cli_proxy_config_path, resolve_helper};
pub use error::QuotioError;
pub use import::{extract_client_keys, import_client_keys};
pub use signature::verify_helper_signature;

pub(crate) fn safe_display_text(value: &str) -> String {
    value
        .chars()
        .filter_map(|ch| {
            if ch.is_whitespace() {
                Some(' ')
            } else if ch.is_control()
                || matches!(
                    ch,
                    '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
            {
                None
            } else {
                Some(ch)
            }
        })
        .collect()
}
