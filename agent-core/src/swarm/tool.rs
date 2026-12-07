//! Dynamic `board` IPC command exposed via [`CommandSet`] only while a session
//! belongs to an active swarm board.

use aither_core::llm::{CallIdentity, Tool, ToolContext, ToolResult, tool::ToolDefinition};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use super::{SwarmError, SwarmService};
use crate::db::SwarmReadMode;
use crate::harness::language::LanguageGuard;
use crate::ipc::CommandSet;

/// Read or post messages on this checkout's shared swarm coordination board.
///
/// `board` reads unread entries, `board post "<message>"` (or `board post - < file` /
/// `board post - <<'EOF'`) posts, and `board members` lists peers.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
#[schemars(extend("x-default-subcommand" = "read"))]
pub enum BoardArgs {
    /// Read new messages posted after this session's cursor (or from `--since` / `--all`).
    Read {
        /// Read messages starting at this sequence number (`>= 1`).
        #[serde(default)]
        since: Option<u64>,
        /// Read from sequence `1` instead of only unread messages.
        #[serde(default)]
        all: bool,
        /// Maximum number of messages to return in this page.
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Post a message to the swarm board.
    ///
    /// Include `@<name>` or `@<session-id>` in the message to wake specific peers.
    Post {
        /// Message text to post. Pass inline or pass `-` to read from stdin
        /// (`< file`, `<<'EOF'`, or a pipe).
        #[schemars(extend("x-positional" = true, "x-stdin" = "explicit"))]
        message: String,
    },
    /// List the working sessions currently attached to this checkout's swarm board.
    Members,
}

impl Default for BoardArgs {
    fn default() -> Self {
        Self::Read {
            since: None,
            all: false,
            limit: None,
        }
    }
}

/// Internal `Tool` implementation providing the schema, `--help`, and execution
/// for `board`.
#[derive(Clone)]
pub struct BoardTool {
    swarm: SwarmService,
    session_id: String,
    languages: Option<LanguageGuard>,
}

impl std::fmt::Debug for BoardTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoardTool")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl BoardTool {
    /// Builds the `board` tool for `session_id`.
    #[must_use]
    pub const fn new(swarm: SwarmService, session_id: String) -> Self {
        Self {
            swarm,
            session_id,
            languages: None,
        }
    }

    /// Refuses board posts outside the working language `guard` enforces.
    #[must_use]
    pub fn with_languages(mut self, guard: LanguageGuard) -> Self {
        self.languages = Some(guard);
        self
    }

    async fn execute(&self, args: BoardArgs) -> Result<ToolResult, String> {
        let output = match args {
            BoardArgs::Read { since, all, limit } => {
                let mode = if all {
                    SwarmReadMode::All
                } else if let Some(seq) = since {
                    SwarmReadMode::Since(seq)
                } else {
                    SwarmReadMode::Unread
                };
                self.swarm
                    .read_board(&self.session_id, mode, limit)
                    .await
                    .map_err(|e| e.to_string())?
            }
            BoardArgs::Post { message } => {
                if message.trim().is_empty() {
                    return Err(SwarmError::EmptyMessage.to_string());
                }
                if let Some(guard) = &self.languages {
                    guard
                        .check_working(
                            message.trim(),
                            crate::harness::language::WorkingText::Internal,
                        )
                        .map_err(|refusal| {
                            crate::agent::notices::language_refused(refusal).to_string()
                        })?;
                }
                self.swarm
                    .post_message(&self.session_id, message.trim_end())
                    .await
                    .map_err(|e| e.to_string())?
            }
            BoardArgs::Members => self
                .swarm
                .list_members(&self.session_id)
                .await
                .map_err(|e| e.to_string())?,
        };
        Ok(ToolResult::text(output))
    }
}

/// A `board` call failed: the swarm service, the session db or the agent
/// link could not complete the read or post.
#[derive(Debug, thiserror::Error)]
#[error("board call failed: {0}")]
pub struct BoardCallError(String);

impl Tool for BoardTool {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("board")
    }

    type Arguments = BoardArgs;
    type Res = ToolResult;
    type Error = BoardCallError;

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: ToolContext,
    ) -> Result<Self::Res, Self::Error> {
        self.execute(args).await.map_err(BoardCallError)
    }
}

/// Dynamic [`CommandSet`] exposing `board` while a session is in an active swarm.
///
/// Active requires `[experimental] swarm = true` and `> 1` working sessions in
/// the same checkout.
#[derive(Clone)]
pub struct BoardCommandSet {
    tool: BoardTool,
    definition: ToolDefinition,
}

impl std::fmt::Debug for BoardCommandSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoardCommandSet")
            .field("session_id", &self.tool.session_id)
            .finish_non_exhaustive()
    }
}

impl BoardCommandSet {
    /// Builds the dynamic command set for `tool`.
    #[must_use]
    pub fn new(tool: BoardTool) -> Self {
        let definition = ToolDefinition::new(&tool);
        Self { tool, definition }
    }
}

impl CommandSet for BoardCommandSet {
    fn definitions(&self) -> Vec<ToolDefinition> {
        if self
            .tool
            .swarm
            .active_board_for(&self.tool.session_id)
            .is_some()
        {
            vec![self.definition.clone()]
        } else {
            Vec::new()
        }
    }

    async fn call(
        &self,
        name: &str,
        _call: Option<CallIdentity>,
        arguments: Value,
    ) -> Result<ToolResult, String> {
        if name != "board" {
            return Err(format!("unknown swarm command '{name}'"));
        }
        let args: BoardArgs = if arguments.is_null()
            || arguments.as_object().is_some_and(serde_json::Map::is_empty)
        {
            BoardArgs::default()
        } else {
            serde_json::from_value(arguments)
                .map_err(|error| format!("invalid `board` arguments: {error}"))?
        };
        self.tool.execute(args).await
    }
}
