//! Tool argument projection for streaming UI summaries.
//!
//! The agent streams tool-call arguments as JSON, often arriving as
//! incomplete fragments (`{"description":"Get curr`). The frontend wants
//! to surface a stable summary label as soon as any field is readable,
//! without re-implementing partial-JSON parsing in TypeScript.
//!
//! This module repairs the partial JSON via `partial-json-fixer`, parses
//! it with `serde_json`, and projects only the string fields each tool
//! variant cares about. Each projection is `Option<String>` — `None` when
//! the field hasn't streamed in yet, `Some(value)` once readable.

use aither_sandbox::{JobInputArgs, JobReadArgs, ShellArgs};
use partial_json_fixer::fix_json;
use serde_json::Value;

use crate::daemon::types::ToolVariant;
use may_protocol::command_reading::CommandReading;

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// Per-variant subset of tool arguments shown in the UI summary chip.
///
/// Fields are populated based on `ToolVariant`:
/// - `terminal/terminal_input/terminal_read` → `description`, `script`
/// - `web_search` → `query`
/// - `web_fetch` → `url`
/// - browser → `action`, `target`
/// - task / ask / session / generic → `description`, `prompt` where applicable
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolSummary {
    /// What the call does, in one line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The terminal call's script.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    /// A search call's query.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// A fetch or browser call's URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// A browser call's action.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// A browser call's target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// A task or ask call's prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// How May reads a `terminal` call's script. Present once the call's
    /// arguments are complete, so a half-streamed script is never read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reading: Option<CommandReading>,
    /// The interpreter a `terminal` call's script runs under; decides its
    /// highlighting. Present once the arguments are complete and carry a
    /// valid interpreter; absent for a call whose model wrote none, which
    /// is shell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interpreter: Option<String>,
    /// Whether a `terminal` call requested `sandbox: "unsandboxed"` (`unsafe` mode).
    #[serde(default, skip_serializing_if = "is_false")]
    pub unsandboxed: bool,
    /// Why a `terminal`, `terminal_input` or `terminal_read`
    /// call's complete arguments do not deserialize into the tool's argument
    /// type. Present only once the arguments are complete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments_error: Option<String>,
}

impl ToolSummary {
    /// Returns `true` iff at least one field is populated.
    #[must_use]
    pub const fn has_any(&self) -> bool {
        self.reading.is_some()
            || self.interpreter.is_some()
            || self.unsandboxed
            || self.arguments_error.is_some()
            || self.description.is_some()
            || self.script.is_some()
            || self.query.is_some()
            || self.url.is_some()
            || self.action.is_some()
            || self.target.is_some()
            || self.prompt.is_some()
    }

    /// Returns `true` iff every field is `None`. Used by serde to skip
    /// emitting the `summary` object on the wire when there's nothing yet.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.has_any()
    }
}

fn pick(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The wire name of an interpreter, as it serializes in the arguments.
const fn interpreter_name(interpreter: aither_sandbox::Interpreter) -> &'static str {
    match interpreter {
        aither_sandbox::Interpreter::Shell => "shell",
        aither_sandbox::Interpreter::Python => "python",
    }
}

/// Why `arguments` do not deserialize into the argument type of a native
/// terminal tool, or `None` for a match and for any other tool.
fn arguments_error(arguments: &str, variant: ToolVariant) -> Option<String> {
    fn check<T: serde::de::DeserializeOwned>(arguments: &str) -> Option<String> {
        serde_json::from_str::<T>(arguments)
            .err()
            .map(|error| error.to_string())
    }
    match variant {
        ToolVariant::Terminal => check::<ShellArgs>(arguments),
        ToolVariant::TerminalInput => check::<JobInputArgs>(arguments),
        ToolVariant::TerminalRead => check::<JobReadArgs>(arguments),
        _ => None,
    }
}

/// Like [`project_tool_summary`] for complete arguments.
///
/// The call has ended, so arguments that are not JSON at all — which in a
/// stream are only an unfinished fragment — also report their
/// `arguments_error`.
#[must_use]
pub fn project_final_tool_summary(arguments_raw: &str, variant: ToolVariant) -> ToolSummary {
    let mut summary = project_tool_summary(arguments_raw, variant);
    if summary.arguments_error.is_none() && !arguments_raw.trim().is_empty() {
        summary.arguments_error = arguments_error(arguments_raw, variant);
    }
    summary
}

/// Project a `ToolSummary` from cumulative arguments JSON for the given
/// variant. Empty / unparseable input returns an all-`None` summary.
#[must_use]
pub fn project_tool_summary(arguments_raw: &str, variant: ToolVariant) -> ToolSummary {
    let trimmed = arguments_raw.trim();
    if trimmed.is_empty() {
        return ToolSummary::default();
    }
    // `fix_json` repairs the fragment textually (one pass, no intermediate
    // tree); the single serde parse then performs JSON unescaping. This
    // replaces the previous repair-parse → re-serialize → re-parse round
    // trip, which did three full passes per streamed delta.
    let (value, complete): (Value, bool) = match serde_json::from_str(trimmed) {
        Ok(v) => (v, true),
        Err(_) => match serde_json::from_str(&fix_json(trimmed)) {
            Ok(v) => (v, false),
            Err(_) => return ToolSummary::default(),
        },
    };
    if !value.is_object() {
        return ToolSummary::default();
    }

    // A document that parses whole is complete, so its type error is final.
    let arguments_error = if complete {
        arguments_error(trimmed, variant)
    } else {
        None
    };
    ToolSummary {
        arguments_error,
        ..project_fields(&value, variant, complete)
    }
}

fn project_fields(fields: &Value, variant: ToolVariant, complete: bool) -> ToolSummary {
    let pick = |key: &str| pick(fields, key);
    match variant {
        ToolVariant::Terminal => {
            let script = pick("script");
            let reading = script
                .as_deref()
                .filter(|_| complete)
                .map(CommandReading::of);
            let interpreter = complete
                .then(|| {
                    fields.get("interpreter").and_then(|value| {
                        serde_json::from_value::<aither_sandbox::Interpreter>(value.clone()).ok()
                    })
                })
                .flatten()
                .map(|interpreter| interpreter_name(interpreter).to_string());
            let unsandboxed = fields
                .get("sandbox")
                .and_then(Value::as_str)
                .is_some_and(|mode| mode == "unsandboxed");
            ToolSummary {
                description: pick("description"),
                script,
                reading,
                interpreter,
                unsandboxed,
                ..ToolSummary::default()
            }
        }
        ToolVariant::TerminalInput | ToolVariant::TerminalRead => ToolSummary {
            description: pick("description"),
            script: pick("script"),
            ..ToolSummary::default()
        },
        ToolVariant::WebSearch => ToolSummary {
            query: pick("query"),
            ..ToolSummary::default()
        },
        ToolVariant::WebFetch => ToolSummary {
            url: pick("url"),
            ..ToolSummary::default()
        },
        ToolVariant::Browser => ToolSummary {
            action: pick("action"),
            target: pick("target").or_else(|| pick("url")),
            ..ToolSummary::default()
        },
        // A compaction takes no arguments.
        ToolVariant::Compact => ToolSummary::default(),
        ToolVariant::Task | ToolVariant::Ask | ToolVariant::Session | ToolVariant::Generic => {
            ToolSummary {
                description: pick("description"),
                prompt: pick("prompt"),
                ..ToolSummary::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Summary projection MUST surface `description` first for terminal
    /// variants, since the user sees the description in the summary chip
    /// long before the script bytes finish streaming. Anyone tempted to
    /// reorder these fields should fail this test.
    #[test]
    fn terminal_summary_extracts_description_and_script_progressively() {
        let frames = [
            "{\"",
            "{\"description",
            "{\"description\":\"",
            "{\"description\":\"Get",
            "{\"description\":\"Get current local time",
            "{\"description\":\"Get current local time\",\"script",
            "{\"description\":\"Get current local time\",\"script\":\"date",
            "{\"description\":\"Get current local time\",\"script\":\"date +%s\"}",
        ];
        let mut prior_desc: Option<String> = None;
        for frame in frames {
            let s = project_tool_summary(frame, ToolVariant::Terminal);
            // Description must monotonically grow once it appears — never
            // disappear, never get replaced by the empty default.
            if let Some(d) = &s.description {
                if let Some(prev) = &prior_desc {
                    assert!(
                        d.starts_with(prev),
                        "description regressed: {prev:?} -> {d:?}"
                    );
                }
                prior_desc = Some(d.clone());
            }
        }
        // Final frame: both fields populated.
        let final_summary = project_tool_summary(frames.last().unwrap(), ToolVariant::Terminal);
        assert_eq!(
            final_summary.description.as_deref(),
            Some("Get current local time")
        );
        assert_eq!(final_summary.script.as_deref(), Some("date +%s"));
    }

    /// The interpreter is projected only once the arguments are complete:
    /// a half-streamed `"interpreter"` token never flips a call's language.
    #[test]
    fn a_terminal_call_projects_its_interpreter_once_complete() {
        for (arguments, expected) in [
            (
                r#"{"description":"d","script":"print(1)","interpreter":"python"}"#,
                Some("python"),
            ),
            (
                r#"{"description":"d","script":"echo hi","interpreter":"shell"}"#,
                Some("shell"),
            ),
            (r#"{"description":"d","script":"echo hi"}"#, None),
            // A value no Interpreter deserializes stays absent → shell.
            (
                r#"{"description":"d","script":"x","interpreter":"node"}"#,
                None,
            ),
        ] {
            assert_eq!(
                project_tool_summary(arguments, ToolVariant::Terminal)
                    .interpreter
                    .as_deref(),
                expected,
                "{arguments}"
            );
        }
        // Incomplete arguments project no interpreter even when the value
        // already streamed through.
        let streaming = r#"{"description":"d","script":"print(1)","interpreter":"python""#;
        assert!(
            project_tool_summary(streaming, ToolVariant::Terminal)
                .interpreter
                .is_none()
        );
    }

    #[test]
    fn a_terminal_call_is_read_only_once_its_arguments_are_complete() {
        let streaming = "{\"description\":\"x\",\"script\":\"cat a.rs";
        assert!(
            project_tool_summary(streaming, ToolVariant::Terminal)
                .reading
                .is_none()
        );
        let complete = "{\"description\":\"x\",\"script\":\"cat a.rs\"}";
        let summary = project_tool_summary(complete, ToolVariant::Terminal);
        let reading = summary.reading.expect("complete arguments are read");
        assert_eq!(reading.steps[0].line, "Read a.rs");
        let other = project_tool_summary(complete, ToolVariant::TerminalInput);
        assert!(other.reading.is_none());
    }

    /// `terminal` arguments carrying every field `TerminalArgs` requires.
    const VALID_TERMINAL_ARGUMENTS: &str =
        "{\"description\":\"List files\",\"script\":\"ls\",\"timeout\":10}";

    #[test]
    fn complete_arguments_that_miss_the_tool_schema_report_the_error() {
        let missing = "{\"command\":\"ls\"}";
        let summary = project_tool_summary(missing, ToolVariant::Terminal);
        let error = summary.arguments_error.expect("script is missing");
        assert!(error.contains("script"), "{error}");
        for variant in [ToolVariant::TerminalInput, ToolVariant::TerminalRead] {
            assert!(
                project_tool_summary("{}", variant)
                    .arguments_error
                    .is_some(),
                "{variant:?}"
            );
        }
        let valid = project_tool_summary(VALID_TERMINAL_ARGUMENTS, ToolVariant::Terminal);
        assert!(valid.arguments_error.is_none());
        assert!(
            project_tool_summary(missing, ToolVariant::WebSearch)
                .arguments_error
                .is_none()
        );
    }

    #[test]
    fn a_streaming_fragment_reports_no_argument_error() {
        let fragment = "{\"description\":\"x\"";
        assert!(
            project_tool_summary(fragment, ToolVariant::Terminal)
                .arguments_error
                .is_none()
        );
        assert!(
            project_tool_summary("not json", ToolVariant::Terminal)
                .arguments_error
                .is_none()
        );
    }

    #[test]
    fn a_finished_call_with_non_json_arguments_reports_the_error() {
        let summary = project_final_tool_summary("not json", ToolVariant::Terminal);
        assert!(summary.arguments_error.is_some());
        assert!(
            project_final_tool_summary(VALID_TERMINAL_ARGUMENTS, ToolVariant::Terminal)
                .arguments_error
                .is_none()
        );
        assert!(
            project_final_tool_summary("", ToolVariant::Terminal)
                .arguments_error
                .is_none()
        );
    }

    #[test]
    fn empty_input_returns_default_summary() {
        let s = project_tool_summary("", ToolVariant::Terminal);
        assert!(!s.has_any());
        let s2 = project_tool_summary("   ", ToolVariant::Terminal);
        assert!(!s2.has_any());
    }

    #[test]
    fn web_search_extracts_query_only() {
        let s = project_tool_summary(
            "{\"query\":\"may agent\",\"description\":\"ignored here\"}",
            ToolVariant::WebSearch,
        );
        assert_eq!(s.query.as_deref(), Some("may agent"));
        assert!(s.description.is_none());
    }

    #[test]
    fn browser_falls_back_to_url_when_target_missing() {
        let s = project_tool_summary(
            "{\"action\":\"navigate\",\"url\":\"https://example.com\"}",
            ToolVariant::Browser,
        );
        assert_eq!(s.action.as_deref(), Some("navigate"));
        assert_eq!(s.target.as_deref(), Some("https://example.com"));
    }

    #[test]
    fn malformed_input_yields_empty_summary_without_panic() {
        let s = project_tool_summary("not json at all !!!", ToolVariant::Terminal);
        assert!(!s.has_any());
    }
}
