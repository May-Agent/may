//! File-editing mode for a session's managed shell, policies and prompts.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Which file-editing mechanism a session exposes to the model.
///
/// - [`EditMode::Patch`]: contextual edits via `apply_patch` (default).
/// - [`EditMode::Hashline`]: hash-anchored reads and edits via `search` and
///   `edit`; `apply_patch` is omitted from the tool bundle and bypassing
///   `edit` raises a one-shot alert.
/// - [`EditMode::Hybrid`]: both `apply_patch` and hashline `search`/`edit` are
///   available together; bare reads stay verbatim for `apply_patch` while
///   `search` is invoked explicitly when preparing `edit` anchors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditMode {
    /// Contextual multi-file patching via `apply_patch` (default).
    #[default]
    Patch,
    /// Hash-anchored search and editing via `search` / `edit` only.
    Hashline,
    /// Both `apply_patch` and hashline `search` / `edit` available together.
    Hybrid,
}

impl EditMode {
    /// Stable lowercase identifier used in configuration and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Patch => "patch",
            Self::Hashline => "hashline",
            Self::Hybrid => "hybrid",
        }
    }

    /// Whether `apply_patch` is available in this mode (`Patch` and `Hybrid`).
    #[must_use]
    pub const fn uses_apply_patch(self) -> bool {
        matches!(self, Self::Patch | Self::Hybrid)
    }

    /// Whether hashline `search`/`edit` binaries and `rag` renaming of semantic
    /// code search are active (`Hashline` and `Hybrid`).
    #[must_use]
    pub const fn uses_hashline(self) -> bool {
        matches!(self, Self::Hashline | Self::Hybrid)
    }

    /// Whether bare read commands (`cat`/`head`/`tail`/`sed`/`rg`/`nl`) are
    /// automatically rewritten into `search …` (`Hashline` only).
    ///
    /// In `Hybrid`, bare reads remain verbatim so `apply_patch` context is not
    /// polluted by `N#HH|` anchors; `search` is invoked explicitly when needed.
    #[must_use]
    pub const fn auto_rewrites_reads(self) -> bool {
        matches!(self, Self::Hashline)
    }

    /// Whether `apply_patch` must be stripped from the prepared tool bundle
    /// (`Hashline` only).
    #[must_use]
    pub const fn strips_apply_patch(self) -> bool {
        matches!(self, Self::Hashline)
    }

    /// Whether existing-file edits are restricted exclusively to `edit`
    /// (`Hashline` only). In `Hybrid`, `apply_patch` is equally first-class.
    #[must_use]
    pub const fn enforces_hashline_only(self) -> bool {
        matches!(self, Self::Hashline)
    }
}

impl fmt::Display for EditMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::EditMode;

    #[test]
    fn default_is_patch_and_mode_capabilities_match_contract() {
        assert_eq!(EditMode::default(), EditMode::Patch);

        assert!(EditMode::Patch.uses_apply_patch());
        assert!(!EditMode::Patch.uses_hashline());
        assert!(!EditMode::Patch.auto_rewrites_reads());
        assert!(!EditMode::Patch.strips_apply_patch());
        assert!(!EditMode::Patch.enforces_hashline_only());

        assert!(!EditMode::Hashline.uses_apply_patch());
        assert!(EditMode::Hashline.uses_hashline());
        assert!(EditMode::Hashline.auto_rewrites_reads());
        assert!(EditMode::Hashline.strips_apply_patch());
        assert!(EditMode::Hashline.enforces_hashline_only());

        assert!(EditMode::Hybrid.uses_apply_patch());
        assert!(EditMode::Hybrid.uses_hashline());
        assert!(!EditMode::Hybrid.auto_rewrites_reads());
        assert!(!EditMode::Hybrid.strips_apply_patch());
        assert!(!EditMode::Hybrid.enforces_hashline_only());
    }

    #[test]
    fn serde_round_trips_all_variants() {
        for (mode, wire) in [
            (EditMode::Patch, "\"patch\""),
            (EditMode::Hashline, "\"hashline\""),
            (EditMode::Hybrid, "\"hybrid\""),
        ] {
            assert_eq!(serde_json::to_string(&mode).unwrap(), wire);
            assert_eq!(serde_json::from_str::<EditMode>(wire).unwrap(), mode);
        }
    }
}
