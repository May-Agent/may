//! The shell May gives its agents: the limits, output budgets, wording and
//! tool identities `aither_sandbox::Shell` is assembled with, and the sandbox
//! it runs in.

mod approval;
mod assembly;
mod budgets;
mod environment;
mod hashline_rewrite;
mod output_treatment;
mod pipeline_plan;
mod python_shim;
mod settings;
mod tools;
mod wording;
mod writable_dirs;

pub use approval::ServerApproval;
pub use assembly::{ShellAssembly, ShellAssemblyError};
pub use budgets::ShellBudgets;
pub use environment::{HostSession, SessionEnvironmentError};
pub use hashline_rewrite::{HashlineReadRewriter, HashlineRewrite};
pub use output_treatment::FileReadsAreVerbatim;
pub use pipeline_plan::MayPipelinePlanner;
pub use settings::{
    INPUT_TOOL, MONITOR_TOOL, READ_TOOL, SHELL_TOOL, description_policy_for, monitor_settings,
    shell_tool_settings,
};
pub use tools::{ShellFileReferences, ShellToolkit, shell_restore_roots};
pub use wording::MayShellWording;
pub use writable_dirs::WritableDirs;
