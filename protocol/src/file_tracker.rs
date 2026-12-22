#![allow(
    clippy::disallowed_methods,
    reason = "synchronous git tree tracker driven from a dedicated worker thread"
)]
//! Per-session file-change tracking backed by detached git trees.
//!
//! For every writable root the tracker keeps a shadow repository: `GIT_DIR`
//! under the session `state_dir`, `--work-tree` pointed at the root. The
//! baseline is a tree hash produced by `git add -A` + `git write-tree`; no
//! commits are created, so no author identity is needed and the user's own
//! `.git` (if any) is never touched. `git diff` between the previous and
//! current tree yields the changes attributable to one terminal call.
//!
//! The current baseline is persisted in a `diff-base` file inside each
//! shadow repository, so reopening a session continues tracking from the
//! state the last session left behind instead of re-attributing old changes.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A writable directory to track, with repo-local exclude patterns.
#[derive(Debug, Clone)]
pub struct TrackedRootSpec {
    /// Absolute path of the directory to watch.
    pub worktree: PathBuf,
    /// Additional entries for the shadow repo's `info/exclude`
    /// (paths relative to `worktree`).
    pub excludes: Vec<String>,
    /// Display name for the root in diffs, when the tracked path itself is
    /// uninformative (e.g. a session clone named `repos/<slug>`).
    pub label: Option<String>,
}

impl TrackedRootSpec {
    /// Track `worktree` with no extra excludes (the root's own
    /// `.gitignore` rules still apply).
    #[must_use]
    pub const fn new(worktree: PathBuf) -> Self {
        Self {
            worktree,
            excludes: Vec::new(),
            label: None,
        }
    }

    /// Add an `info/exclude` entry relative to the worktree root.
    #[must_use]
    pub fn exclude(mut self, pattern: impl Into<String>) -> Self {
        self.excludes.push(pattern.into());
        self
    }

    /// Name the root for display instead of its path.
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Track a git checkout, excluding every other linked worktree that
    /// lives under it so sibling PR trees are not session changes.
    #[must_use]
    pub fn checkout(worktree: PathBuf) -> Self {
        nested_worktree_excludes(&worktree)
            .into_iter()
            .fold(Self::new(worktree), Self::exclude)
    }
}

/// One file's line-change counts inside a [`RootDiff`].
#[derive(Debug, Clone)]
pub struct FileStat {
    /// Path relative to the root, as `git diff --numstat` reports it.
    pub path: PathBuf,
    /// Lines added. `0` for binary files, which numstat marks `-`.
    pub additions: usize,
    /// Lines deleted. `0` for binary files.
    pub deletions: usize,
}

/// File changes in one tracked root: attributed to one terminal call, or
/// the accumulated session state against its starting tree.
#[derive(Debug, Clone)]
pub struct RootDiff {
    /// Tracked root the diff is relative to.
    pub root: PathBuf,
    /// Display name of the root, when one was given in the spec.
    pub label: Option<String>,
    /// Per-file line counts, in `git diff` path order.
    pub changes: Vec<FileStat>,
    /// Added lines across all files.
    pub additions: usize,
    /// Deleted lines across all files.
    pub deletions: usize,
}

/// Errors that prevent tracking from being set up.
#[derive(Debug, thiserror::Error)]
pub enum TrackerError {
    /// The `git` binary is unavailable.
    #[error("git is not available: {0}")]
    GitUnavailable(String),
    /// Filesystem error while preparing tracker state.
    #[error("tracker state error: {0}")]
    Io(#[from] io::Error),
    /// A git command failed.
    #[error("git {args} failed in {worktree}: {stderr}")]
    Command {
        /// Arguments passed to git.
        args: String,
        /// Worktree the command targeted.
        worktree: String,
        /// Captured stderr.
        stderr: String,
    },
}

/// Name of the file inside each shadow `GIT_DIR` holding the last tree hash.
const BASE_FILE: &str = "diff-base";

/// Name of the file holding the tree the root started the session with —
/// the fixed reference the session-wide change list diffs against.
const SESSION_BASE_FILE: &str = "session-base";

/// Name of the file listing rewind checkpoints: `<tree>\t<id>` per line.
/// Entries are written by [`FileChangeTracker::mark_prompt`], where `id`
/// is `prompt:<message row id>` and `tree` is the state when the prompt's
/// turn started. Restoring one gives the code state at that turn boundary.
const CHECKPOINTS_FILE: &str = "checkpoints";

#[derive(Debug)]
struct TrackedRoot {
    worktree: PathBuf,
    label: Option<String>,
    git_dir: PathBuf,
    tree: String,
    /// Tree the session's change list diffs against; set once, never moved.
    session_base: String,
}

/// Session-scoped tracker. Owns no background work itself — callers drive
/// [`FileChangeTracker::snapshot`] at call boundaries.
#[derive(Debug)]
pub struct FileChangeTracker {
    state_dir: PathBuf,
    roots: Vec<TrackedRoot>,
}

impl FileChangeTracker {
    /// Create a tracker under `state_dir` watching `roots`.
    ///
    /// Fails fast when `git` cannot be executed or the state directory
    /// cannot be created; individual roots that fail to initialize are
    /// skipped with a warning.
    ///
    /// # Errors
    /// Returns [`TrackerError::GitUnavailable`] when `git --version` fails,
    /// or [`TrackerError::Io`] when `state_dir` cannot be created.
    pub fn new(state_dir: PathBuf, roots: Vec<TrackedRootSpec>) -> Result<Self, TrackerError> {
        check_git_available()?;
        std::fs::create_dir_all(&state_dir)?;
        let mut tracker = Self {
            state_dir,
            roots: Vec::new(),
        };
        for spec in roots {
            let worktree = spec.worktree.clone();
            if let Err(error) = tracker.add_root(spec) {
                tracing::warn!(
                    worktree = %worktree.display(),
                    %error,
                    "skipping untrackable root"
                );
            }
        }
        tracker.prune_stale_shadow_repos()?;
        Ok(tracker)
    }

    /// Begin tracking an additional root (e.g. a newly granted workdir).
    ///
    /// Returns `false` when the root is already covered by an existing
    /// tracked root.
    ///
    /// # Errors
    /// Returns [`TrackerError`] when the shadow repository cannot be
    /// initialized or the baseline tree cannot be written.
    pub fn add_root(&mut self, spec: TrackedRootSpec) -> Result<bool, TrackerError> {
        let normalized = normalize_path(&spec.worktree);
        let covered = self
            .roots
            .iter()
            .any(|root| normalized == root.worktree || normalized.starts_with(&root.worktree));
        if covered {
            return Ok(false);
        }
        self.insert_root(TrackedRootSpec {
            worktree: normalized,
            ..spec
        })?;
        Ok(true)
    }

    /// Diff every root's worktree against its stored baseline WITHOUT
    /// advancing baselines or recording checkpoints — a live view of the
    /// running call's pending changes. The `snapshot` at call end still
    /// attributes the same changes once.
    #[must_use]
    pub fn preview(&self) -> Vec<RootDiff> {
        let mut diffs = Vec::new();
        for root in &self.roots {
            match preview_root(root) {
                Ok(Some(diff)) => diffs.push(diff),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        worktree = %root.worktree.display(),
                        %error,
                        "file diff preview failed for root"
                    );
                }
            }
        }
        diffs
    }

    /// Advance every root's baseline and return the diffs accumulated since
    /// the previous snapshot, attributable to the call that just ended.
    ///
    /// Roots whose git operations fail are logged and skipped; their
    /// baselines stay put so the next snapshot still sees the accumulated
    /// change.
    #[must_use]
    pub fn snapshot(&mut self) -> Vec<RootDiff> {
        let mut diffs = Vec::new();
        for root in &mut self.roots {
            match snapshot_root(root) {
                Ok(Some(diff)) => diffs.push(diff),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        worktree = %root.worktree.display(),
                        %error,
                        "file diff snapshot failed for root"
                    );
                }
            }
        }
        diffs
    }

    /// Files changed across the session: every root's worktree diffed
    /// against the tree it started with. Baselines and checkpoints are
    /// untouched, so a per-call snapshot still attributes only its own
    /// slice.
    #[must_use]
    pub fn status(&self) -> Vec<RootDiff> {
        let mut diffs = Vec::new();
        for root in &self.roots {
            match status_root(root) {
                Ok(Some(diff)) => diffs.push(diff),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        worktree = %root.worktree.display(),
                        %error,
                        "file status failed for root"
                    );
                }
            }
        }
        diffs
    }

    /// Record a prompt checkpoint: the tree every root has right now,
    /// keyed by `mark_id` (`prompt:<message row id>`). Unlike
    /// [`Self::snapshot`], the baseline is untouched — the mark is a pure
    /// lookup point for a later [`Self::rewind`].
    ///
    /// Roots whose git operations fail are logged and skipped.
    pub fn mark_prompt(&mut self, mark_id: &str) {
        for root in &mut self.roots {
            if let Err(error) = mark_root(root, mark_id) {
                tracing::warn!(
                    worktree = %root.worktree.display(),
                    %error,
                    "prompt checkpoint failed for root"
                );
            }
        }
    }

    /// Restore every root to the state it had at `mark_id`
    /// (`prompt:<message row id>`).
    ///
    /// Rewinding is point-in-time: later changes are undone too. Returns
    /// the revert diff per affected root (empty when no mark applies or
    /// the root already matches it). The baseline moves to the restored
    /// tree so later diffs measure from the rewound state.
    #[must_use]
    pub fn rewind(&mut self, mark_id: &str) -> Vec<RootDiff> {
        let mut diffs = Vec::new();
        for root in &mut self.roots {
            match rewind_root(root, mark_id) {
                Ok(Some(diff)) => diffs.push(diff),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        worktree = %root.worktree.display(),
                        %error,
                        "file rewind failed for root"
                    );
                }
            }
        }
        diffs
    }

    /// Remove shadow repositories under `state_dir` that no tracked root
    /// owns — leftovers of a root set that changed since the session's
    /// tracker state was written.
    fn prune_stale_shadow_repos(&self) -> Result<(), TrackerError> {
        let expected: std::collections::HashSet<PathBuf> =
            self.roots.iter().map(|root| root.git_dir.clone()).collect();
        for entry in std::fs::read_dir(&self.state_dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "git")
                && path.is_dir()
                && !expected.contains(&path)
            {
                std::fs::remove_dir_all(&path)?;
            }
        }
        Ok(())
    }

    fn insert_root(&mut self, spec: TrackedRootSpec) -> Result<(), TrackerError> {
        let spec = TrackedRootSpec {
            worktree: normalize_path(&spec.worktree),
            ..spec
        };
        let git_dir = self
            .state_dir
            .join(format!("{}.git", shadow_key(&spec.worktree)));
        if !git_dir.join("HEAD").exists() {
            init_bare(&git_dir).map_err(|stderr| TrackerError::Command {
                args: format!("init --bare -b main {}", git_dir.display()),
                worktree: spec.worktree.display().to_string(),
                stderr,
            })?;
        }
        write_excludes(&git_dir, &spec.excludes)?;
        let tree = match std::fs::read_to_string(git_dir.join(BASE_FILE)) {
            Ok(saved) => saved.trim().to_string(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let tree = write_tree(&git_dir, &spec.worktree)?;
                std::fs::write(git_dir.join(BASE_FILE), &tree)?;
                tree
            }
            Err(error) => return Err(TrackerError::Io(error)),
        };
        let session_base = match std::fs::read_to_string(git_dir.join(SESSION_BASE_FILE)) {
            Ok(saved) => saved.trim().to_string(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                std::fs::write(git_dir.join(SESSION_BASE_FILE), &tree)?;
                tree.clone()
            }
            Err(error) => return Err(TrackerError::Io(error)),
        };
        self.roots.push(TrackedRoot {
            worktree: spec.worktree,
            label: spec.label,
            git_dir,
            tree,
            session_base,
        });
        Ok(())
    }
}

/// Stable key for a root's shadow repository: the normalized worktree path
/// hashed, so reordered or shrunken root sets cannot reattribute another
/// root's baselines and checkpoints.
/// `info/exclude` patterns for git worktrees nested under `root`, relative
/// to `root`. The checkout at `root` itself is kept.
fn nested_worktree_excludes(root: &Path) -> Vec<String> {
    let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["worktree", "list", "--porcelain"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let root = normalize_path(root);
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .filter_map(|path| {
            let path = normalize_path(&path);
            if path == root {
                return None;
            }
            let rel = path.strip_prefix(&root).ok()?;
            Some(format!("{}/", rel.display()))
        })
        .collect()
}

fn shadow_key(worktree: &Path) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(worktree.as_os_str().as_encoded_bytes());
    let mut key = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(key, "{byte:02x}");
    }
    key
}

/// Canonicalize `path` through its deepest existing ancestor, so paths that
/// do not exist yet still compare correctly against tracked roots
/// (`/var/...` vs `/private/var/...` on macOS and similar symlinked
/// prefixes).
fn normalize_path(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut cursor = path;
    loop {
        if let Ok(resolved) = cursor.canonicalize() {
            return missing
                .iter()
                .rev()
                .fold(resolved, |acc, part| acc.join(part));
        }
        let Some(parent) = cursor.parent() else {
            return path.to_path_buf();
        };
        match cursor.file_name() {
            Some(name) => missing.push(name.to_os_string()),
            None => return path.to_path_buf(),
        }
        cursor = parent;
    }
}

fn check_git_available() -> Result<(), TrackerError> {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|_| ())
        .map_err(|error| TrackerError::GitUnavailable(error.to_string()))
}

/// Run `git` with the shadow repo + worktree attached, returning trimmed
/// stdout. `stderr` becomes the error payload on non-zero exit.
fn run_git(git_dir: &Path, worktree: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .arg(format!("--git-dir={}", git_dir.display()))
        .arg(format!("--work-tree={}", worktree.display()))
        .args(args);
    let output = command
        .output()
        .map_err(|error| format!("spawn failed: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// Create a bare shadow repository. `git init` rejects the
/// `--git-dir`/`--work-tree` flag form for a not-yet-existing dir, so the
/// path goes as a positional argument instead.
fn init_bare(git_dir: &Path) -> Result<(), String> {
    let output = Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(git_dir)
        .output()
        .map_err(|error| format!("spawn failed: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn write_tree(git_dir: &Path, worktree: &Path) -> Result<String, TrackerError> {
    run_git(git_dir, worktree, &["add", "-A"]).map_err(|stderr| TrackerError::Command {
        args: "add -A".to_string(),
        worktree: worktree.display().to_string(),
        stderr,
    })?;
    run_git(git_dir, worktree, &["write-tree"]).map_err(|stderr| TrackerError::Command {
        args: "write-tree".to_string(),
        worktree: worktree.display().to_string(),
        stderr,
    })
}

fn write_excludes(git_dir: &Path, excludes: &[String]) -> Result<(), TrackerError> {
    if excludes.is_empty() {
        return Ok(());
    }
    let info_dir = git_dir.join("info");
    std::fs::create_dir_all(&info_dir)?;
    let mut content = excludes.join("\n");
    content.push('\n');
    std::fs::write(info_dir.join("exclude"), content)?;
    Ok(())
}

/// Refresh `root`'s index and return the diff against its stored baseline,
/// or `None` when the tree is unchanged.
fn snapshot_root(root: &mut TrackedRoot) -> Result<Option<RootDiff>, TrackerError> {
    let tree = write_tree(&root.git_dir, &root.worktree)?;
    if tree == root.tree {
        return Ok(None);
    }
    let diff = numstat_diff(root, &root.tree.clone(), &tree)?;
    std::fs::write(root.git_dir.join(BASE_FILE), &tree)?;
    root.tree = tree;
    Ok(diff)
}

/// Refresh `root`'s index and diff the worktree against the stored baseline,
/// leaving the baseline and checkpoints untouched.
fn preview_root(root: &TrackedRoot) -> Result<Option<RootDiff>, TrackerError> {
    let tree = write_tree(&root.git_dir, &root.worktree)?;
    if tree == root.tree {
        return Ok(None);
    }
    numstat_diff(root, &root.tree, &tree)
}

/// Refresh `root`'s index and diff the worktree against the tree the
/// session started from.
fn status_root(root: &TrackedRoot) -> Result<Option<RootDiff>, TrackerError> {
    let tree = write_tree(&root.git_dir, &root.worktree)?;
    if tree == root.session_base {
        return Ok(None);
    }
    numstat_diff(root, &root.session_base, &tree)
}

/// Per-file change counts between two trees of `root`. `None` when nothing
/// differs visibly (e.g. mode-only churn on normalizing filesystems).
fn numstat_diff(
    root: &TrackedRoot,
    from: &str,
    to: &str,
) -> Result<Option<RootDiff>, TrackerError> {
    let text = run_git(
        &root.git_dir,
        &root.worktree,
        &["diff", "--numstat", "-z", "--no-renames", from, to],
    )
    .map_err(|stderr| TrackerError::Command {
        args: format!("diff --numstat -z --no-renames {from} {to}"),
        worktree: root.worktree.display().to_string(),
        stderr,
    })?;
    let changes = parse_numstat(&text);
    if changes.is_empty() {
        return Ok(None);
    }
    let additions = changes.iter().map(|stat| stat.additions).sum();
    let deletions = changes.iter().map(|stat| stat.deletions).sum();
    Ok(Some(RootDiff {
        root: root.worktree.clone(),
        label: root.label.clone(),
        changes,
        additions,
        deletions,
    }))
}

/// Record `tree` as a prompt checkpoint keyed by `mark_id`. The tree is
/// refreshed from the worktree, so changes no tool call was attributed
/// (hand edits, background jobs) are captured too.
fn mark_root(root: &TrackedRoot, mark_id: &str) -> Result<(), TrackerError> {
    let tree = write_tree(&root.git_dir, &root.worktree)?;
    record_checkpoint(root, &tree, mark_id)
}

/// Append `<tree>\t<id>` to the root's checkpoint log. `tree` is the state
/// at the turn boundary the id names — the tree a rewind restores.
fn record_checkpoint(
    root: &TrackedRoot,
    tree_before: &str,
    checkpoint_id: &str,
) -> Result<(), TrackerError> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.git_dir.join(CHECKPOINTS_FILE))?;
    writeln!(file, "{tree_before}\t{checkpoint_id}")?;
    Ok(())
}

/// Read the root's checkpoint log as `(tree, checkpoint_id)` pairs.
fn read_checkpoints(root: &TrackedRoot) -> Result<Vec<(String, String)>, TrackerError> {
    let content = match std::fs::read_to_string(root.git_dir.join(CHECKPOINTS_FILE)) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(TrackerError::Io(error)),
    };
    Ok(content
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(tree, id)| (tree.to_string(), id.to_string()))
        .collect())
}

/// Restore `root`'s worktree to the checkpoint recorded for `mark_id`.
/// Returns the revert diff (current → restored), `None` when no mark
/// applies or nothing differs.
fn rewind_root(root: &mut TrackedRoot, mark_id: &str) -> Result<Option<RootDiff>, TrackerError> {
    let checkpoints = read_checkpoints(root)?;
    let Some(target) = checkpoints
        .iter()
        .find(|(_, id)| id == mark_id)
        .map(|(tree, _)| tree.clone())
    else {
        return Ok(None);
    };
    let current = write_tree(&root.git_dir, &root.worktree)?;
    if current == target {
        return Ok(None);
    }
    let diff = numstat_diff(root, &current, &target)?;
    // Point-in-time restore: index ← target tree, write every tracked file,
    // then remove anything that is not in the index (files added after the
    // checkpoint). `clean` honors the shadow repo's info/exclude, so tracker
    // state and scratch dirs are never touched.
    for args in [
        format!("read-tree {target}"),
        "checkout-index -f -a".to_string(),
        "clean -fd".to_string(),
    ] {
        let argv: Vec<&str> = args.split(' ').collect();
        run_git(&root.git_dir, &root.worktree, &argv).map_err(|stderr| TrackerError::Command {
            args,
            worktree: root.worktree.display().to_string(),
            stderr,
        })?;
    }
    std::fs::write(root.git_dir.join(BASE_FILE), &target)?;
    root.tree = target;
    Ok(diff)
}

/// Parse `git diff --numstat -z --no-renames` output: one `adds\tdels\tpath`
/// record per file, NUL-terminated; binary files carry `-` for both counts.
fn parse_numstat(text: &str) -> Vec<FileStat> {
    text.split('\0')
        .filter(|record| !record.is_empty())
        .filter_map(|record| {
            let mut fields = record.splitn(3, '\t');
            let parse =
                |field: Option<&str>| field.and_then(|f| f.parse::<usize>().ok()).unwrap_or(0);
            let additions = parse(fields.next());
            let deletions = parse(fields.next());
            let path = PathBuf::from(fields.next()?);
            Some(FileStat {
                path,
                additions,
                deletions,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn spec(dir: &Path) -> TrackedRootSpec {
        TrackedRootSpec::new(dir.to_path_buf())
    }

    fn tracker() -> (tempfile::TempDir, PathBuf, FileChangeTracker) {
        let temp = tempfile::tempdir().expect("tempdir");
        let worktree = temp.path().join("work");
        fs::create_dir_all(&worktree).expect("workdir");
        let state_dir = temp.path().join("state");
        let tracker =
            FileChangeTracker::new(state_dir, vec![spec(&worktree)]).expect("tracker init");
        (temp, worktree, tracker)
    }

    #[test]
    fn new_file_produces_diff() {
        let (_temp, worktree, mut tracker) = tracker();
        fs::write(worktree.join("hello.txt"), "world\n").expect("write");

        let diffs = tracker.snapshot();

        assert_eq!(diffs.len(), 1);
        let diff = &diffs[0];
        assert_eq!(diff.changes.len(), 1);
        assert_eq!(diff.additions, 1);
        assert_eq!(diff.deletions, 0);
        assert_eq!(diff.changes[0].path, PathBuf::from("hello.txt"));
    }

    #[test]
    fn modify_file_produces_diff() {
        let (_temp, worktree, mut tracker) = tracker();
        fs::write(worktree.join("a.txt"), "one\n").expect("write");
        assert_eq!(tracker.snapshot().len(), 1);

        fs::write(worktree.join("a.txt"), "one\ntwo\n").expect("rewrite");
        let diffs = tracker.snapshot();

        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].additions, 1);
        assert_eq!(diffs[0].deletions, 0);
        assert_eq!(diffs[0].changes[0].path, PathBuf::from("a.txt"));
    }

    #[test]
    fn nested_worktree_is_excluded_from_checkout_spec() {
        let temp = tempfile::tempdir().expect("tempdir");
        let main = temp.path().join("main");
        fs::create_dir_all(&main).expect("main");
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(&main)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", temp.path())
                .status()
                .expect("git");
            assert!(status.success(), "{args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.name=m",
            "-c",
            "user.email=m@e",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);
        let nested = main.join(".worktrees").join("other");
        fs::create_dir_all(nested.parent().expect("parent")).expect("worktrees");
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            nested.to_str().expect("utf8"),
        ]);
        let state_dir = temp.path().join("state");
        let mut tracker =
            FileChangeTracker::new(state_dir, vec![TrackedRootSpec::checkout(main.clone())])
                .expect("tracker");
        fs::write(main.join("root.txt"), "main\n").expect("root file");
        fs::write(nested.join("nested.txt"), "other\n").expect("nested file");
        let diffs = tracker.snapshot();
        assert_eq!(diffs.len(), 1);
        let paths: Vec<_> = diffs[0]
            .changes
            .iter()
            .map(|c| c.path.to_string_lossy().into_owned())
            .collect();
        assert!(paths.iter().any(|p| p == "root.txt"), "{paths:?}");
        assert!(
            paths
                .iter()
                .all(|p| !p.contains("nested") && !p.contains("worktrees")),
            "{paths:?}"
        );
    }

    #[test]
    fn delete_file_produces_diff() {
        let (_temp, worktree, mut tracker) = tracker();
        fs::write(worktree.join("gone.txt"), "bye\n").expect("write");
        assert_eq!(tracker.snapshot().len(), 1);

        fs::remove_file(worktree.join("gone.txt")).expect("remove");
        let diffs = tracker.snapshot();

        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].deletions, 1);
        assert_eq!(diffs[0].changes[0].path, PathBuf::from("gone.txt"));
    }

    #[test]
    fn clean_tree_produces_no_diff() {
        let (_temp, _worktree, mut tracker) = tracker();
        assert!(tracker.snapshot().is_empty());
        assert!(tracker.snapshot().is_empty());
    }

    #[test]
    fn preview_shows_pending_diff_without_moving_baseline() {
        let (_temp, worktree, mut tracker) = tracker();

        // No changes yet — nothing pending.
        assert!(tracker.preview().is_empty());

        fs::write(worktree.join("a.txt"), "one\n").expect("write");
        let first = tracker.preview();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].changes.len(), 1);
        assert_eq!(first[0].additions, 1);

        // The baseline did not move: a second preview shows the same
        // cumulative diff, not an incremental slice.
        assert_eq!(tracker.preview().len(), 1);

        // More changes accumulate into the same preview.
        fs::write(worktree.join("a.txt"), "one\ntwo\n").expect("rewrite");
        let second = tracker.preview();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].additions, 2);

        // The final snapshot attributes the whole diff to the call once.
        let diffs = tracker.snapshot();
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].additions, 2);

        // Baseline advanced now; nothing pending.
        assert!(tracker.preview().is_empty());
    }

    #[test]
    fn gitignored_files_are_not_tracked() {
        let (_temp, worktree, mut tracker) = tracker();
        fs::write(worktree.join(".gitignore"), "ignored/\n").expect("gitignore");
        assert_eq!(tracker.snapshot().len(), 1); // the .gitignore itself

        let ignored = worktree.join("ignored");
        fs::create_dir_all(&ignored).expect("ignored dir");
        fs::write(ignored.join("x.txt"), "nope\n").expect("write ignored");

        assert!(tracker.snapshot().is_empty());
    }

    #[test]
    fn add_root_dedupes_and_tracks() {
        let (temp, worktree, mut tracker) = tracker();
        let nested = worktree.join("nested");
        assert!(!tracker.add_root(spec(&nested)).expect("add nested"));

        let other = temp.path().join("other");
        fs::create_dir_all(&other).expect("other dir");
        assert!(tracker.add_root(spec(&other)).expect("add other"));
        assert_eq!(tracker.roots.len(), 2);

        fs::write(other.join("o.txt"), "data\n").expect("write other");
        let diffs = tracker.snapshot();
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].root, normalize_path(&other));
    }

    #[test]
    fn baseline_persists_across_tracker_instances() {
        let temp = tempfile::tempdir().expect("tempdir");
        let worktree = temp.path().join("work");
        fs::create_dir_all(&worktree).expect("workdir");
        let state_dir = temp.path().join("state");
        fs::write(worktree.join("old.txt"), "before\n").expect("write");
        {
            let mut tracker =
                FileChangeTracker::new(state_dir.clone(), vec![spec(&worktree)]).expect("init");
            fs::write(worktree.join("old.txt"), "changed\n").expect("rewrite");
            assert_eq!(tracker.snapshot().len(), 1);
        }

        // A new tracker must not re-report the change the first one saw.
        let mut tracker = FileChangeTracker::new(state_dir, vec![spec(&worktree)]).expect("reinit");
        assert!(tracker.snapshot().is_empty());
    }

    #[test]
    fn status_reports_cumulative_per_file_changes() {
        let (_temp, worktree, mut tracker) = tracker();
        assert!(tracker.status().is_empty());

        fs::write(worktree.join("a.txt"), "one\n").expect("write");
        fs::create_dir_all(worktree.join("dir")).expect("dir");
        fs::write(worktree.join("dir/b.txt"), "x\ny\n").expect("write");
        let diffs = tracker.status();
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].changes.len(), 2);
        assert_eq!(diffs[0].additions, 3);

        // A snapshot moves the call baseline, not the session base.
        let _ = tracker.snapshot();
        fs::write(worktree.join("a.txt"), "one\ntwo\n").expect("rewrite");
        let diffs = tracker.status();
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].additions, 4);

        // Net-zero churn leaves nothing behind.
        fs::remove_file(worktree.join("a.txt")).expect("remove");
        fs::remove_file(worktree.join("dir/b.txt")).expect("remove");
        assert!(tracker.status().is_empty());
    }

    #[test]
    fn rewind_restores_modified_and_added_files() {
        let (_temp, worktree, mut tracker) = tracker();
        fs::write(worktree.join("a.txt"), "one\n").expect("write");
        tracker.mark_prompt("prompt:1");

        fs::write(worktree.join("a.txt"), "one\ntwo\n").expect("rewrite");
        fs::write(worktree.join("new.txt"), "added\n").expect("add");
        assert_eq!(tracker.snapshot().len(), 1);

        let reverted = tracker.rewind("prompt:1");

        assert_eq!(reverted.len(), 1);
        assert_eq!(fs::read_to_string(worktree.join("a.txt")).unwrap(), "one\n");
        assert!(!worktree.join("new.txt").exists());
        // Baseline moved back: the undo is not re-reported.
        assert!(tracker.snapshot().is_empty());
    }

    #[test]
    fn rewind_restores_deleted_files() {
        let (_temp, worktree, mut tracker) = tracker();
        fs::write(worktree.join("keep.txt"), "here\n").expect("write");
        let _ = tracker.snapshot();
        tracker.mark_prompt("prompt:1");

        fs::remove_file(worktree.join("keep.txt")).expect("remove");
        assert_eq!(tracker.snapshot().len(), 1);

        let reverted = tracker.rewind("prompt:1");

        assert_eq!(reverted.len(), 1);
        assert_eq!(
            fs::read_to_string(worktree.join("keep.txt")).unwrap(),
            "here\n"
        );
    }

    #[test]
    fn rewind_without_mark_is_noop() {
        let (_temp, worktree, mut tracker) = tracker();
        fs::write(worktree.join("x.txt"), "data\n").expect("write");
        let _ = tracker.snapshot();

        assert!(tracker.rewind("prompt:no-such-mark").is_empty());
        assert_eq!(
            fs::read_to_string(worktree.join("x.txt")).unwrap(),
            "data\n"
        );
    }

    #[test]
    fn prompt_mark_restores_state_at_turn_start() {
        let (_temp, worktree, mut tracker) = tracker();
        fs::write(worktree.join("a.txt"), "one\n").expect("write");
        let _ = tracker.snapshot();

        // The turn's Start frame arrived: mark the pre-turn tree.
        tracker.mark_prompt("prompt:7");

        // Later changes — including ones no tool call is attributed.
        fs::write(worktree.join("a.txt"), "changed\n").expect("rewrite");
        fs::write(worktree.join("new.txt"), "added\n").expect("add");

        let reverted = tracker.rewind("prompt:7");

        assert_eq!(reverted.len(), 1);
        assert_eq!(fs::read_to_string(worktree.join("a.txt")).unwrap(), "one\n");
        assert!(!worktree.join("new.txt").exists());
        // Baseline moved back: the undo is not re-reported.
        assert!(tracker.snapshot().is_empty());
    }
}
