//! How May reads a terminal call before it runs.
//!
//! A script is parsed with `brush-parser` into a [`CommandReading`]:
//! - [`CommandReading::steps`]: one [`Step`] per shell command, used by
//!   policy checks, output treatment, write leases and audit logs.
//! - [`CommandReading::summary`]: a single whole-command [`CommandSummary`]
//!   when the entire script reduces to one coherent command (including
//!   read-only output-shaping pipelines such as `rg foo src | head -20`), or
//!   `None` for compound multi-command scripts and unrecognised actions.
//!
//! A command is recognised only from literal words; a variable, a command
//! substitution or a glob where a path is expected stays unknown, never a
//! guessed path. Clients present the whole-command summary rather than
//! rendering individual shell steps line by line.

mod card;
mod describe;
mod patch;
mod recognise;
mod shell;
mod shell_actions;
mod top_level;

use std::path::Path;

use serde::{Deserialize, Serialize};

pub use card::{AnswerCard, AskedCard, Card, RowChange, RowChangeKind, RowView, SubagentState};
pub use patch::{DiffLine, DiffOp, FileChange, FileEdit, Hunk};
pub use shell_actions::{ShellAction, ShellActionKind, inspect_shell_actions};
pub use top_level::{CommandWord, TopLevelSimpleCommand, extract_top_level_simple_commands};

/// A terminal call's script, read into its per-command steps and, when the
/// script reduces to one coherent command, its whole-command summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommandReading {
    /// The script's commands in order.
    pub steps: Vec<Step>,
    /// The single intent the whole script reduces to, or `None` for compound
    /// scripts and scripts containing unrecognised actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Box<CommandSummary>>,
}

/// The single intent a whole terminal script reduces to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommandSummary {
    /// What the whole script does.
    pub intent: Intent,
    /// The whole script in plain words.
    pub line: String,
}

/// One command of a script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    /// How the command follows the one before it.
    pub link: Link,
    /// What the command does.
    pub intent: Intent,
    /// The command in plain words; the source text for an unknown one.
    pub line: String,
}

/// How a command follows the previous one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum Link {
    /// The first command.
    Start,
    /// `|`: it reads the previous command's output.
    Pipe,
    /// `&&`: it runs when the previous command succeeded.
    And,
    /// `||`: it runs when the previous command failed.
    Or,
    /// `;` or a newline: it runs after the previous command.
    Then,
}

/// What one command does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, skyzen::ToSchema)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Intent {
    /// `apply_patch` or a literal shell file write, append or deletion: the
    /// files it changes.
    Edit {
        /// The files the command adds, deletes, moves or updates.
        files: Vec<FileEdit>,
    },
    /// `cat`, `head`, `tail`, `sed -n`, `nl`.
    Read {
        /// The file read.
        path: String,
        /// Which part of it.
        range: ReadRange,
    },
    /// `rg`, `grep`, `fd`, `find`.
    Search {
        /// The program.
        tool: SearchTool,
        /// The pattern or name searched for; absent when listing files.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pattern: Option<String>,
        /// Where it searches; empty means the current directory.
        paths: Vec<String>,
    },
    /// `ls`, `tree`.
    List {
        /// The program.
        tool: ListTool,
        /// What it lists; empty means the current directory.
        paths: Vec<String>,
    },
    /// `git`.
    Git {
        /// The subcommand, when it is the first word after `git`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subcommand: Option<String>,
    },
    /// `cargo`, `bun`, `npm`, `uv`, `make`.
    Build {
        /// The program.
        tool: BuildTool,
        /// The subcommand, when it is the first word after the program.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subcommand: Option<String>,
        /// The script or target a `run` or `make` names.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    /// `tasks`: an edit of the session's `tasks.md` the command's arguments
    /// name; a listing is not one.
    Tasks {
        /// The command's arguments.
        args: Vec<String>,
    },
    /// Anything May does not understand.
    Unknown {
        /// The command as written.
        source: String,
    },
}

/// The part of a file a read covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, skyzen::ToSchema)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ReadRange {
    /// The whole file.
    Whole,
    /// The first `lines` lines.
    Head {
        /// How many.
        lines: u64,
    },
    /// The last `lines` lines.
    Tail {
        /// How many.
        lines: u64,
    },
    /// Lines `start` to `end`, both inclusive.
    Lines {
        /// First line.
        start: u64,
        /// Last line.
        end: u64,
    },
}

/// A program that searches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum SearchTool {
    /// `rg`
    Rg,
    /// `grep`
    Grep,
    /// `fd`
    Fd,
    /// `find`
    Find,
}

/// A program that lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum ListTool {
    /// `ls`
    Ls,
    /// `tree`
    Tree,
}

/// A build or test program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, skyzen::ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum BuildTool {
    /// `cargo`
    Cargo,
    /// `bun`
    Bun,
    /// `npm`
    Npm,
    /// `uv`
    Uv,
    /// `make`
    Make,
}

impl CommandReading {
    /// Reads `script`. A script that does not parse is one unknown step.
    #[must_use]
    pub fn of(script: &str) -> Self {
        shell::read(script, None)
    }

    /// Reads `script` as it runs in `dir`: the files an `apply_patch` updates
    /// are read from there to give each hunk its absolute line numbers, and
    /// existing files targeted by a shell write or append are diffed against
    /// their current contents.
    /// Reads files, so it runs off the event loop.
    #[must_use]
    pub fn of_in(script: &str, dir: &Path) -> Self {
        shell::read(script, Some(dir))
    }

    /// Whether a step writes or edits a file whose pre-edit contents live on
    /// disk, so reading the script in the directory it runs in adds line
    /// numbers or diffs against the existing file.
    #[must_use]
    pub fn updates_files(&self) -> bool {
        self.steps.iter().any(|step| {
            matches!(
                &step.intent,
                Intent::Edit { files }
                    if files.iter().any(|file| match &file.change {
                        FileChange::Add { .. } => true,
                        FileChange::Update { hunks, .. } => !hunks.is_empty(),
                        FileChange::Delete => false,
                    })
            )
        })
    }

    /// The `tasks.md` edits the script makes, in order.
    pub fn tasks_edits(&self) -> impl Iterator<Item = may_tasks::edit::Op> + '_ {
        self.steps.iter().filter_map(|step| match &step.intent {
            Intent::Tasks { args } => may_tasks::edit::parse(args).ok(),
            _ => None,
        })
    }

    /// The whole-command summary when the entire script reduces to one
    /// coherent intent.
    #[must_use]
    pub fn summary(&self) -> Option<&CommandSummary> {
        self.summary.as_deref()
    }

    /// The edited files when the whole script reduces to an [`Intent::Edit`].
    #[must_use]
    pub fn edit_files(&self) -> Option<&[FileEdit]> {
        match self.summary.as_deref().map(|summary| &summary.intent) {
            Some(Intent::Edit { files }) if !files.is_empty() => Some(files),
            _ => None,
        }
    }
}

impl CommandSummary {
    /// A whole-command summary for `intent`, with its plain-words headline.
    #[must_use]
    pub fn new(intent: Intent) -> Self {
        let line = describe::describe(&intent);
        Self { intent, line }
    }
}

impl Step {
    /// A step of `intent` linked by `link`, with its plain-words description.
    #[must_use]
    pub fn new(link: Link, intent: Intent) -> Self {
        let words = describe::describe(&intent);
        Self {
            link,
            intent,
            line: words,
        }
    }
}

#[cfg(test)]
mod tests;
