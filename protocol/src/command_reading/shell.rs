//! Walks the parsed script and turns each command into a step.

use std::collections::HashMap;
use std::path::Path;

use brush_parser::ast::{
    AndOrList, Assignment, AssignmentName, AssignmentValue, Command, CommandPrefixOrSuffixItem,
    IoFileRedirectKind, IoFileRedirectTarget, IoHereDocument, IoRedirect, Pipeline,
    PipelineOperator, SeparatorOperator, SimpleCommand,
};
use brush_parser::word::{Parameter, ParameterExpr, WordPiece, WordPieceWithSource};
use brush_parser::{Parser, ParserOptions};

use super::{
    BuildTool, CommandReading, CommandSummary, FileEdit, Intent, Link, ListTool, ReadRange,
    SearchTool, Step, describe, patch, recognise,
};

/// A command word as May can know it before the script runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Arg {
    /// Fixed text once quoting is removed.
    Literal(String),
    /// Unquoted glob or brace characters: the shell expands it to paths May
    /// cannot see.
    Pattern,
    /// A variable, substitution or anything else computed at run time.
    Dynamic,
}

impl Arg {
    pub(super) fn literal(&self) -> Option<&str> {
        match self {
            Self::Literal(text) => Some(text),
            Self::Pattern | Self::Dynamic => None,
        }
    }
}

/// Where a simple command redirects standard output when the target is a
/// literal file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OutputRedirect {
    /// `>` or `>|`: creates or truncates the file.
    Write(String),
    /// `>>`: creates or appends to the file.
    Append(String),
}

/// A simple command with its words resolved.
struct Simple {
    name: String,
    args: Vec<Arg>,
    /// Text fed to standard input by a here-document or here-string.
    stdin: Option<String>,
    /// Literal file path standard output is redirected to.
    stdout: Option<OutputRedirect>,
}

pub(super) fn read(script: &str, dir: Option<&Path>) -> CommandReading {
    let parsed = Parser::new(script.as_bytes(), &ParserOptions::default()).parse_program();
    let Ok(program) = parsed else {
        return CommandReading {
            steps: vec![unknown(Link::Start, script.trim().to_owned())],
            summary: None,
            generated_title: None,
        };
    };
    let mut steps: Vec<Step> = Vec::new();
    for list in &program.complete_commands {
        for item in &list.0 {
            let link = if steps.is_empty() {
                Link::Start
            } else {
                Link::Then
            };
            if matches!(item.1, SeparatorOperator::Async) {
                steps.push(unknown(link, item.0.to_string()));
            } else {
                and_or(&item.0, link, dir, &mut steps);
            }
        }
    }
    let summary = summarise_program(&program, dir).map(Box::new);
    CommandReading {
        steps,
        summary,
        generated_title: None,
    }
}

enum PipedEdit {
    Recognised(Vec<Intent>),
    Malformed,
}

/// Recognises `cat <<'EOF' | apply_patch` or `cat <<'EOF' | tee [-a] path...`.
fn piped_edit(feed: &Simple, sink: &Simple, dir: Option<&Path>) -> Option<PipedEdit> {
    if feed.name == "cat"
        && feed.args.is_empty()
        && feed.stdout.is_none()
        && sink.stdin.is_none()
        && sink.stdout.is_none()
        && let Some(text) = &feed.stdin
    {
        if sink.name == "apply_patch" && sink.args.is_empty() {
            return Some(
                patch::parse(text, dir).map_or(PipedEdit::Malformed, |files| {
                    PipedEdit::Recognised(vec![Intent::Edit { files }])
                }),
            );
        }
        if sink.name == "tee" {
            return recognise::recognise("tee", &sink.args, Some(text), None, dir)
                .map(PipedEdit::Recognised);
        }
    }
    None
}

fn is_noop_fallback(pipeline: &Pipeline) -> bool {
    if pipeline.bang || pipeline.timed.is_some() || pipeline.seq.len() != 1 {
        return false;
    }
    let Command::Simple(simple) = &pipeline.seq[0] else {
        return false;
    };
    let Some(simple) = simple_command(simple) else {
        return false;
    };
    matches!(simple.name.as_str(), "true" | ":")
        && simple.args.is_empty()
        && simple.stdin.is_none()
        && simple.stdout.is_none()
}

fn join_cd_path(cd_dir: &str, path: &str) -> String {
    if path.starts_with('/') {
        return path.to_owned();
    }
    let base = cd_dir.trim_end_matches('/');
    if path == "." {
        return if base.is_empty() {
            "/".to_owned()
        } else {
            base.to_owned()
        };
    }
    let rel = path.strip_prefix("./").unwrap_or(path);
    if base.is_empty() {
        format!("/{rel}")
    } else {
        format!("{base}/{rel}")
    }
}

fn apply_leading_cd(intent: Intent, leading_cd: Option<&str>) -> Intent {
    let Some(cd_dir) = leading_cd else {
        return intent;
    };
    match intent {
        Intent::Edit { files } => Intent::Edit {
            files: files
                .into_iter()
                .map(|mut file| {
                    file.path = join_cd_path(cd_dir, &file.path);
                    file
                })
                .collect(),
        },
        Intent::Read { path, range } => Intent::Read {
            path: join_cd_path(cd_dir, &path),
            range,
        },
        Intent::Search {
            tool,
            pattern,
            paths,
        } => {
            let paths = if paths.is_empty() {
                vec![cd_dir.to_owned()]
            } else {
                paths.iter().map(|p| join_cd_path(cd_dir, p)).collect()
            };
            Intent::Search {
                tool,
                pattern,
                paths,
            }
        }
        Intent::List { tool, paths } => {
            let paths = if paths.is_empty() {
                vec![cd_dir.to_owned()]
            } else {
                paths.iter().map(|p| join_cd_path(cd_dir, p)).collect()
            };
            Intent::List { tool, paths }
        }
        other => other,
    }
}

/// Static state tracked sequentially while summarising a whole script.
#[derive(Default)]
struct SummaryState {
    /// Variables assigned purely literal values earlier in the same script.
    vars: HashMap<String, String>,
    /// Working directory tracked from literal `cd` commands.
    cwd: Option<String>,
}

impl SummaryState {
    fn apply_assignment(&mut self, assignment: &Assignment) {
        let AssignmentName::VariableName(name) = &assignment.name else {
            return;
        };
        if assignment.append {
            self.vars.remove(name);
            return;
        }
        match &assignment.value {
            AssignmentValue::Scalar(word) => {
                if let Arg::Literal(value) = resolve_with_vars(&word.value, Some(&self.vars)) {
                    self.vars.insert(name.clone(), value);
                } else {
                    self.vars.remove(name);
                }
            }
            AssignmentValue::Array(_) => {
                self.vars.remove(name);
            }
        }
    }

    fn apply_cd(&mut self, target: Option<&str>) {
        match target {
            Some(path) if !path.is_empty() && !path.starts_with('-') => {
                self.cwd = Some(
                    self.cwd
                        .as_ref()
                        .map_or_else(|| path.to_owned(), |prev| join_cd_path(prev, path)),
                );
            }
            _ => self.cwd = None,
        }
    }

    fn effective_dir(&self, base: Option<&Path>) -> Option<std::path::PathBuf> {
        match (base, &self.cwd) {
            (Some(base), Some(cwd)) => Some(base.join(cwd)),
            (Some(base), None) => Some(base.to_path_buf()),
            (None, _) => None,
        }
    }
}

enum PipelineOutcome {
    /// Pure setup/scaffolding (`VAR=...`, `cd`, `set`, `pwd`, redirect-less `echo`/`printf`, `true`, `:`).
    Scaffolding,
    /// Scaffolding when paired with other actions, or a standalone command if nothing else ran (`mkdir`).
    SoftScaffolding(Intent),
    /// One or more recognised intents (multiple for `cat a b`).
    Actions(Vec<Intent>),
    /// Unrecognised command or control flow.
    Unknown,
}

fn is_pure_assignment(simple: &SimpleCommand) -> bool {
    simple.word_or_name.is_none()
        && simple.suffix.is_none()
        && simple.prefix.as_ref().is_some_and(|prefix| {
            !prefix.0.is_empty()
                && prefix
                    .0
                    .iter()
                    .all(|item| matches!(item, CommandPrefixOrSuffixItem::AssignmentWord(..)))
        })
}

fn apply_export_like_assignments(simple: &SimpleCommand, state: &mut SummaryState) -> bool {
    let Some(name_word) = &simple.word_or_name else {
        return false;
    };
    let Arg::Literal(name) = resolve_with_vars(&name_word.value, Some(&state.vars)) else {
        return false;
    };
    if !matches!(name.as_str(), "export" | "local" | "readonly" | "declare") {
        return false;
    }
    let Some(suffix) = &simple.suffix else {
        return true;
    };
    for item in &suffix.0 {
        match item {
            CommandPrefixOrSuffixItem::AssignmentWord(assignment, _) => {
                state.apply_assignment(assignment);
            }
            CommandPrefixOrSuffixItem::Word(word) => {
                if let Arg::Literal(lit) = resolve_with_vars(&word.value, Some(&state.vars)) {
                    if let Some((var, rhs)) = lit.split_once('=')
                        && !var.is_empty()
                        && !var.starts_with('-')
                    {
                        state.vars.insert(var.to_owned(), rhs.to_owned());
                    }
                } else if let Some((var, _)) = word.value.split_once('=') {
                    state.vars.remove(var);
                }
            }
            _ => return false,
        }
    }
    true
}

fn summarise_program(
    program: &brush_parser::ast::Program,
    dir: Option<&Path>,
) -> Option<CommandSummary> {
    let mut state = SummaryState::default();
    let mut actions: Vec<Intent> = Vec::new();
    let mut soft_scaffolding: Vec<Intent> = Vec::new();

    for list in &program.complete_commands {
        for item in &list.0 {
            if matches!(item.1, SeparatorOperator::Async) {
                return None;
            }
            let mut parts: Vec<(PipelineOperator, &Pipeline)> = item.0.iter().collect();
            while parts.len() >= 2
                && parts
                    .last()
                    .is_some_and(|(op, pipe)| *op == PipelineOperator::Or && is_noop_fallback(pipe))
            {
                parts.pop();
            }
            for (_, pipe) in parts {
                match classify_pipeline(pipe, &mut state, dir) {
                    PipelineOutcome::Scaffolding => {}
                    PipelineOutcome::SoftScaffolding(intent) => soft_scaffolding.push(intent),
                    PipelineOutcome::Actions(mut intents) => actions.append(&mut intents),
                    PipelineOutcome::Unknown => return None,
                }
            }
        }
    }

    if actions.is_empty() {
        if soft_scaffolding.len() == 1 {
            return Some(CommandSummary::new(soft_scaffolding.pop()?));
        }
        return aggregate_actions(soft_scaffolding);
    }

    aggregate_actions(actions)
}

fn classify_pipeline(
    pipeline: &Pipeline,
    state: &mut SummaryState,
    dir: Option<&Path>,
) -> PipelineOutcome {
    if pipeline.bang || pipeline.timed.is_some() || pipeline.seq.is_empty() {
        return PipelineOutcome::Unknown;
    }

    // Pure variable assignment (`D=/path/...`) or `export VAR=val`.
    if pipeline.seq.len() == 1
        && let Command::Simple(simple) = &pipeline.seq[0]
    {
        if is_pure_assignment(simple) {
            if let Some(prefix) = &simple.prefix {
                for item in &prefix.0 {
                    if let CommandPrefixOrSuffixItem::AssignmentWord(assignment, _) = item {
                        state.apply_assignment(assignment);
                    }
                }
            }
            return PipelineOutcome::Scaffolding;
        }
        if apply_export_like_assignments(simple, state) {
            return PipelineOutcome::Scaffolding;
        }
    }

    let stages: Option<Vec<Simple>> = pipeline
        .seq
        .iter()
        .map(|command| match command {
            Command::Simple(simple) => simple_command_for_summary(simple, &state.vars),
            _ => None,
        })
        .collect();
    let Some(stages) = stages else {
        return PipelineOutcome::Unknown;
    };

    if stages.len() == 1 {
        let only = &stages[0];
        if only.stdin.is_none() && only.stdout.is_none() {
            match only.name.as_str() {
                "cd" => {
                    let target = match only.args.as_slice() {
                        [arg] => arg.literal(),
                        _ => None,
                    };
                    state.apply_cd(target);
                    return PipelineOutcome::Scaffolding;
                }
                "set" | "shopt" | "pwd" | "true" | ":" | "echo" | "printf" => {
                    return PipelineOutcome::Scaffolding;
                }
                "mkdir" => {
                    return PipelineOutcome::SoftScaffolding(Intent::Command {
                        program: "mkdir".to_owned(),
                        subcommand: None,
                        detail: None,
                    });
                }
                _ => {}
            }
        }
    }

    let eff_dir = state.effective_dir(dir);
    let eff_dir_ref = eff_dir.as_deref();
    let cwd = state.cwd.as_deref();

    if stages.len() == 2
        && let Some(matched) = piped_edit(&stages[0], &stages[1], eff_dir_ref)
    {
        let PipedEdit::Recognised(intents) = matched else {
            return PipelineOutcome::Unknown;
        };
        if intents.is_empty() {
            return PipelineOutcome::Unknown;
        }
        let intents = intents
            .into_iter()
            .map(|intent| apply_leading_cd(intent, cwd))
            .collect();
        return PipelineOutcome::Actions(intents);
    }

    let first = &stages[0];
    if stages.len() == 1 {
        if let Some(intents) = recognise::recognise(
            &first.name,
            &first.args,
            first.stdin.as_deref(),
            first.stdout.as_ref(),
            eff_dir_ref,
        ) {
            let intents = intents
                .into_iter()
                .map(|intent| apply_leading_cd(intent, cwd))
                .collect();
            return PipelineOutcome::Actions(intents);
        }
        if let Some(intent) = recognise::recognise_summary_command(
            &first.name,
            &first.args,
            first.stdin.as_deref(),
            first.stdout.as_ref(),
            eff_dir_ref,
        ) {
            return PipelineOutcome::Actions(vec![apply_leading_cd(intent, cwd)]);
        }
        return PipelineOutcome::Unknown;
    }

    // Multi-stage pipeline: primary producer + read-only stdin filters.
    let primary = recognise::recognise_summary_command(
        &first.name,
        &first.args,
        first.stdin.as_deref(),
        first.stdout.as_ref(),
        eff_dir_ref,
    );
    let Some(mut intent) = primary else {
        return PipelineOutcome::Unknown;
    };
    if matches!(
        intent,
        Intent::Edit { .. } | Intent::Tasks { .. } | Intent::Unknown { .. }
    ) {
        return PipelineOutcome::Unknown;
    }
    intent = apply_leading_cd(intent, cwd);
    let mut refined_read = false;
    for stage in &stages[1..] {
        let Some(filter) = recognise::stdin_filter(
            &stage.name,
            &stage.args,
            stage.stdin.as_deref(),
            stage.stdout.as_ref(),
        ) else {
            return PipelineOutcome::Unknown;
        };
        if !refined_read {
            match (&intent, filter) {
                (
                    Intent::Read {
                        path,
                        range: ReadRange::Whole,
                    },
                    recognise::StdinFilter::Search { tool, pattern },
                ) => {
                    intent = Intent::Search {
                        tool,
                        pattern,
                        paths: vec![path.clone()],
                    };
                    refined_read = true;
                }
                (
                    Intent::Read {
                        path,
                        range: ReadRange::Whole,
                    },
                    recognise::StdinFilter::Slice(slice_range),
                ) => {
                    intent = Intent::Read {
                        path: path.clone(),
                        range: slice_range,
                    };
                    refined_read = true;
                }
                (_, recognise::StdinFilter::Transform) => {}
                _ => {
                    refined_read = true;
                }
            }
        }
    }
    PipelineOutcome::Actions(vec![intent])
}

/// Pushes `item` into `out` if not already present (preserving order).
fn push_unique(out: &mut Vec<String>, item: String) {
    if !out.iter().any(|existing| existing == &item) {
        out.push(item);
    }
}

fn aggregate_actions(mut actions: Vec<Intent>) -> Option<CommandSummary> {
    if actions.is_empty() {
        return None;
    }
    if actions.len() == 1 {
        return Some(CommandSummary::new(actions.pop()?));
    }

    // 1. Primary Edit dominance (when all other actions are read-only/inspection).
    let has_edit = actions.iter().any(|a| matches!(a, Intent::Edit { .. }));
    if has_edit {
        let all_auxiliary_readonly = actions.iter().all(|a| {
            matches!(
                a,
                Intent::Edit { .. }
                    | Intent::Read { .. }
                    | Intent::List { .. }
                    | Intent::Search { .. }
            )
        });
        if all_auxiliary_readonly {
            let mut merged_files: Vec<FileEdit> = Vec::new();
            let mut edit_count = 0usize;
            let total = actions.len();
            for action in actions {
                if let Intent::Edit { files } = action {
                    edit_count += 1;
                    merged_files.extend(files);
                }
            }
            let intent = Intent::Edit {
                files: merged_files,
            };
            let line = describe::describe(&intent);
            return Some(CommandSummary::with_line(intent, line, total > edit_count));
        }
    }

    // 2. Primary Tasks dominance.
    if let Some(pos) = actions
        .iter()
        .position(|a| matches!(a, Intent::Tasks { .. }))
        && actions.iter().all(|a| {
            matches!(
                a,
                Intent::Tasks { .. }
                    | Intent::Read { .. }
                    | Intent::List { .. }
                    | Intent::Search { .. }
            )
        })
    {
        let has_other = actions.len() > 1;
        let intent = actions.swap_remove(pos);
        let line = describe::describe(&intent);
        return Some(CommandSummary::with_line(intent, line, has_other));
    }

    // 3. Same-family aggregation.
    if let Some(summary) = aggregate_same_family(&actions, false) {
        return Some(summary);
    }

    // 4. Primary Build / Git / Command dominance over auxiliary Read / List / Search.
    let builds: Vec<Intent> = actions
        .iter()
        .filter(|a| matches!(a, Intent::Build { .. }))
        .cloned()
        .collect();
    if !builds.is_empty()
        && actions.iter().all(|a| {
            matches!(
                a,
                Intent::Build { .. }
                    | Intent::Read { .. }
                    | Intent::List { .. }
                    | Intent::Search { .. }
            )
        })
    {
        return aggregate_same_family(&builds, actions.len() > builds.len());
    }

    let gits: Vec<Intent> = actions
        .iter()
        .filter(|a| matches!(a, Intent::Git { .. }))
        .cloned()
        .collect();
    if !gits.is_empty()
        && actions.iter().all(|a| {
            matches!(
                a,
                Intent::Git { .. }
                    | Intent::Read { .. }
                    | Intent::List { .. }
                    | Intent::Search { .. }
            )
        })
    {
        return aggregate_same_family(&gits, actions.len() > gits.len());
    }

    let commands: Vec<Intent> = actions
        .iter()
        .filter(|a| matches!(a, Intent::Command { .. }))
        .cloned()
        .collect();
    if !commands.is_empty()
        && actions.iter().all(|a| {
            matches!(
                a,
                Intent::Command { .. }
                    | Intent::Read { .. }
                    | Intent::List { .. }
                    | Intent::Search { .. }
            )
        })
    {
        return aggregate_same_family(&commands, actions.len() > commands.len());
    }

    // 5. Pure inspection mix (Search > Read > List).
    if actions.iter().all(|a| {
        matches!(
            a,
            Intent::Search { .. } | Intent::Read { .. } | Intent::List { .. }
        )
    }) {
        let searches: Vec<Intent> = actions
            .iter()
            .filter(|a| matches!(a, Intent::Search { .. }))
            .cloned()
            .collect();
        if !searches.is_empty() {
            return aggregate_same_family(&searches, actions.len() > searches.len());
        }
        let reads: Vec<Intent> = actions
            .iter()
            .filter(|a| matches!(a, Intent::Read { .. }))
            .cloned()
            .collect();
        if !reads.is_empty() {
            return aggregate_same_family(&reads, actions.len() > reads.len());
        }
    }

    None
}

fn aggregate_same_family(actions: &[Intent], has_other: bool) -> Option<CommandSummary> {
    if actions.is_empty() {
        return None;
    }
    if actions.len() == 1 {
        let intent = actions[0].clone();
        let line = describe::describe(&intent);
        return Some(CommandSummary::with_line(intent, line, has_other));
    }

    // All Git
    if actions.iter().all(|a| matches!(a, Intent::Git { .. })) {
        let mut subs = Vec::new();
        for action in actions {
            if let Intent::Git {
                subcommand: Some(sub),
            } = action
            {
                push_unique(&mut subs, sub.clone());
            }
        }
        let subcommand = (!subs.is_empty()).then(|| subs.join(", "));
        let intent = Intent::Git { subcommand };
        let line = describe::describe(&intent);
        return Some(CommandSummary::with_line(intent, line, true));
    }

    // All Build
    if actions.iter().all(|a| matches!(a, Intent::Build { .. })) {
        let mut tools: Vec<BuildTool> = Vec::new();
        let mut subs = Vec::new();
        for action in actions {
            if let Intent::Build {
                tool,
                subcommand,
                target,
            } = action
            {
                if !tools.contains(tool) {
                    tools.push(*tool);
                }
                if let Some(sub) = subcommand {
                    let label = target
                        .as_ref()
                        .map_or_else(|| sub.clone(), |t| format!("{sub} {t}"));
                    push_unique(&mut subs, label);
                } else if let Some(t) = target {
                    push_unique(&mut subs, t.clone());
                }
            }
        }
        if tools.len() == 1 {
            let intent = Intent::Build {
                tool: tools[0],
                subcommand: (!subs.is_empty()).then(|| subs.join(", ")),
                target: None,
            };
            let line = describe::describe(&intent);
            return Some(CommandSummary::with_line(intent, line, true));
        }
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        let intent = Intent::Command {
            program: names.join(", "),
            subcommand: None,
            detail: None,
        };
        let line = describe::describe(&intent);
        return Some(CommandSummary::with_line(intent, line, true));
    }

    // All Read
    if actions.iter().all(|a| matches!(a, Intent::Read { .. })) {
        let mut paths = Vec::new();
        for action in actions {
            if let Intent::Read { path, .. } = action {
                push_unique(&mut paths, path.clone());
            }
        }
        if paths.len() == 1 {
            let intent = Intent::Read {
                path: paths.remove(0),
                range: ReadRange::Whole,
            };
            let line = describe::describe(&intent);
            return Some(CommandSummary::with_line(intent, line, true));
        }
        let line = if paths.len() == 2 {
            format!("Read {}, {}", paths[0], paths[1])
        } else {
            format!("Read {} files", paths.len())
        };
        let intent = Intent::Read {
            path: paths[0].clone(),
            range: ReadRange::Whole,
        };
        return Some(CommandSummary::with_line(intent, line, true));
    }

    // All Search
    if actions.iter().all(|a| matches!(a, Intent::Search { .. })) {
        let mut patterns = Vec::new();
        let mut paths = Vec::new();
        let first_tool = match &actions[0] {
            Intent::Search { tool, .. } => *tool,
            _ => SearchTool::Rg,
        };
        for action in actions {
            if let Intent::Search {
                pattern,
                paths: action_paths,
                ..
            } = action
            {
                if let Some(pat) = pattern {
                    push_unique(&mut patterns, pat.clone());
                }
                for p in action_paths {
                    push_unique(&mut paths, p.clone());
                }
            }
        }
        let pattern = match patterns.len() {
            0 => None,
            1 => Some(patterns.remove(0)),
            2 => Some(format!("{}, {}", patterns[0], patterns[1])),
            n => Some(format!("{} (+{} more)", patterns[0], n - 1)),
        };
        let intent = Intent::Search {
            tool: first_tool,
            pattern,
            paths: if paths.len() <= 2 { paths } else { Vec::new() },
        };
        let line = describe::describe(&intent);
        return Some(CommandSummary::with_line(intent, line, true));
    }

    // All List
    if actions.iter().all(|a| matches!(a, Intent::List { .. })) {
        let mut paths = Vec::new();
        let first_tool = match &actions[0] {
            Intent::List { tool, .. } => *tool,
            _ => ListTool::Ls,
        };
        for action in actions {
            if let Intent::List {
                paths: action_paths,
                ..
            } = action
            {
                for p in action_paths {
                    push_unique(&mut paths, p.clone());
                }
            }
        }
        let intent = Intent::List {
            tool: first_tool,
            paths: paths.clone(),
        };
        let line = if paths.len() > 2 {
            format!("List {} directories", paths.len())
        } else {
            describe::describe(&intent)
        };
        return Some(CommandSummary::with_line(intent, line, true));
    }

    // All Command
    if actions.iter().all(|a| matches!(a, Intent::Command { .. })) {
        let mut programs = Vec::new();
        let mut subs = Vec::new();
        for action in actions {
            if let Intent::Command {
                program,
                subcommand,
                ..
            } = action
            {
                push_unique(&mut programs, program.clone());
                if let Some(sub) = subcommand {
                    push_unique(&mut subs, sub.clone());
                }
            }
        }
        let intent = if programs.len() == 1 {
            Intent::Command {
                program: programs.remove(0),
                subcommand: (!subs.is_empty()).then(|| subs.join(", ")),
                detail: None,
            }
        } else {
            Intent::Command {
                program: programs.join(", "),
                subcommand: None,
                detail: None,
            }
        };
        let line = describe::describe(&intent);
        return Some(CommandSummary::with_line(intent, line, true));
    }

    None
}

fn unknown(link: Link, source: String) -> Step {
    Step::new(link, Intent::Unknown { source })
}

fn and_or(list: &AndOrList, first: Link, dir: Option<&Path>, steps: &mut Vec<Step>) {
    for (index, (operator, pipeline)) in list.iter().enumerate() {
        let link = match (index, operator) {
            (0, _) => first,
            (_, PipelineOperator::And) => Link::And,
            (_, PipelineOperator::Or) => Link::Or,
        };
        self::pipeline(pipeline, link, dir, steps);
    }
}

fn pipeline(pipeline: &Pipeline, first: Link, dir: Option<&Path>, steps: &mut Vec<Step>) {
    if pipeline.bang || pipeline.timed.is_some() {
        steps.push(unknown(first, pipeline.to_string()));
        return;
    }
    let stages: Vec<Option<Simple>> = pipeline
        .seq
        .iter()
        .map(|command| match command {
            Command::Simple(simple) => simple_command(simple),
            _ => None,
        })
        .collect();
    let mut index = 0;
    while index < pipeline.seq.len() {
        let link = if index == 0 { first } else { Link::Pipe };
        // A patch or heredoc piped in: `cat <<'EOF' | apply_patch` or `cat <<'EOF' | tee ...`.
        if let (Some(Some(feed)), Some(Some(sink))) = (stages.get(index), stages.get(index + 1))
            && let Some(matched) = piped_edit(feed, sink, dir)
        {
            match matched {
                PipedEdit::Recognised(intents) => {
                    for (offset, intent) in intents.into_iter().enumerate() {
                        let link = if offset == 0 { link } else { Link::Then };
                        steps.push(Step::new(link, intent));
                    }
                }
                PipedEdit::Malformed => steps.push(unknown(
                    link,
                    format!("{} | {}", pipeline.seq[index], pipeline.seq[index + 1]),
                )),
            }
            index += 2;
            continue;
        }
        let intents = stages[index].as_ref().and_then(|simple| {
            recognise::recognise(
                &simple.name,
                &simple.args,
                simple.stdin.as_deref(),
                simple.stdout.as_ref(),
                dir,
            )
        });
        match intents {
            Some(intents) => {
                for (offset, intent) in intents.into_iter().enumerate() {
                    let link = if offset == 0 { link } else { Link::Then };
                    steps.push(Step::new(link, intent));
                }
            }
            None => steps.push(unknown(link, pipeline.seq[index].to_string())),
        }
        index += 1;
    }
}

/// Resolves a simple command, or `None` when something about it (an
/// assignment, a dynamic redirect, a process substitution) is beyond
/// what a recognised command may carry.
fn simple_command(command: &SimpleCommand) -> Option<Simple> {
    simple_command_inner(command, None, false)
}

/// Like [`simple_command`], but expands statically tracked literal variables
/// and allows command-scoped environment prefixes (`RUST_LOG=debug cargo test`)
/// for whole-command summarisation.
fn simple_command_for_summary(
    command: &SimpleCommand,
    vars: &HashMap<String, String>,
) -> Option<Simple> {
    simple_command_inner(command, Some(vars), true)
}

fn simple_command_inner(
    command: &SimpleCommand,
    vars: Option<&HashMap<String, String>>,
    allow_env_prefix: bool,
) -> Option<Simple> {
    let name = match resolve_with_vars(&command.word_or_name.as_ref()?.value, vars) {
        Arg::Literal(name) => name,
        Arg::Pattern | Arg::Dynamic => return None,
    };
    let mut args = Vec::new();
    let mut stdin = None;
    let mut stdout = None;
    let items = command
        .prefix
        .iter()
        .flat_map(|prefix| prefix.0.iter())
        .chain(command.suffix.iter().flat_map(|suffix| suffix.0.iter()));
    for item in items {
        match item {
            CommandPrefixOrSuffixItem::Word(word) => {
                args.push(resolve_with_vars(&word.value, vars));
            }
            CommandPrefixOrSuffixItem::IoRedirect(redirect) => {
                match redirect_effect_with_vars(redirect, vars)? {
                    Redirect::Stdin(text) => {
                        if stdin.replace(text).is_some() {
                            return None;
                        }
                    }
                    Redirect::Stdout(output) => {
                        if stdout.replace(output).is_some() {
                            return None;
                        }
                    }
                    Redirect::Ignored => {}
                }
            }
            CommandPrefixOrSuffixItem::AssignmentWord(..) if allow_env_prefix => {}
            CommandPrefixOrSuffixItem::AssignmentWord(..)
            | CommandPrefixOrSuffixItem::ProcessSubstitution(..) => return None,
        }
    }
    Some(Simple {
        name,
        args,
        stdin,
        stdout,
    })
}

/// What a redirect does that May reads.
enum Redirect {
    /// It feeds this text to standard input.
    Stdin(String),
    /// It writes or appends standard output to a literal file path.
    Stdout(OutputRedirect),
    /// It only routes output away from the terminal.
    Ignored,
}

/// Removes leading tab characters from every line of a `<<-` here-document.
fn strip_heredoc_tabs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        out.push_str(line.trim_start_matches('\t'));
    }
    out
}

/// The effect of a redirect, or `None` for one May cannot read.
fn redirect_effect_with_vars(
    redirect: &IoRedirect,
    vars: Option<&HashMap<String, String>>,
) -> Option<Redirect> {
    match redirect {
        IoRedirect::HereDocument(
            fd,
            IoHereDocument {
                remove_tabs,
                requires_expansion,
                doc,
                ..
            },
        ) if fd.is_none() || *fd == Some(0) => {
            if *requires_expansion && doc.value.contains(['$', '`', '\\']) {
                return None;
            }
            let text = if *remove_tabs {
                strip_heredoc_tabs(&doc.value)
            } else {
                doc.value.clone()
            };
            Some(Redirect::Stdin(text))
        }
        IoRedirect::HereString(fd, word) if fd.is_none() || *fd == Some(0) => {
            match resolve_with_vars(&word.value, vars) {
                Arg::Literal(mut text) => {
                    // Bash appends a trailing newline to every here-string.
                    text.push('\n');
                    Some(Redirect::Stdin(text))
                }
                Arg::Pattern | Arg::Dynamic => None,
            }
        }
        // `2>&1` only routes output away from the terminal.
        IoRedirect::File(
            _,
            IoFileRedirectKind::DuplicateOutput,
            IoFileRedirectTarget::Duplicate(_) | IoFileRedirectTarget::Fd(_),
        ) => Some(Redirect::Ignored),
        // `2>/dev/null` discards standard error without touching any file.
        IoRedirect::File(
            Some(2),
            IoFileRedirectKind::Write | IoFileRedirectKind::Clobber | IoFileRedirectKind::Append,
            IoFileRedirectTarget::Filename(word),
        ) if resolve_with_vars(&word.value, vars).literal() == Some("/dev/null") => {
            Some(Redirect::Ignored)
        }
        // Standard output (`>` / `>|` / `>>`) to a literal file path.
        IoRedirect::File(
            fd,
            kind @ (IoFileRedirectKind::Write
            | IoFileRedirectKind::Clobber
            | IoFileRedirectKind::Append),
            IoFileRedirectTarget::Filename(word),
        ) if fd.is_none() || *fd == Some(1) => {
            let Arg::Literal(path) = resolve_with_vars(&word.value, vars) else {
                return None;
            };
            if path.is_empty() {
                return None;
            }
            if path == "/dev/null" {
                return Some(Redirect::Ignored);
            }
            let output = match kind {
                IoFileRedirectKind::Write | IoFileRedirectKind::Clobber => {
                    OutputRedirect::Write(path)
                }
                IoFileRedirectKind::Append => OutputRedirect::Append(path),
                _ => return None,
            };
            Some(Redirect::Stdout(output))
        }
        IoRedirect::HereDocument(..)
        | IoRedirect::HereString(..)
        | IoRedirect::File(..)
        | IoRedirect::OutputAndError(..) => None,
    }
}

/// Removes the quoting from a word; anything the shell computes or expands
/// is not a literal unless `vars` provides a statically tracked literal value.
fn resolve_with_vars(word: &str, vars: Option<&HashMap<String, String>>) -> Arg {
    let Ok(pieces) = brush_parser::word::parse(word, &ParserOptions::default()) else {
        return Arg::Dynamic;
    };
    let mut text = String::new();
    let mut pattern = false;
    match pieces_text(&pieces, &mut text, &mut pattern, vars) {
        Some(()) if pattern => Arg::Pattern,
        Some(()) => Arg::Literal(text),
        None => Arg::Dynamic,
    }
}

fn pieces_text(
    pieces: &[WordPieceWithSource],
    text: &mut String,
    pattern: &mut bool,
    vars: Option<&HashMap<String, String>>,
) -> Option<()> {
    for WordPieceWithSource { piece, .. } in pieces {
        match piece {
            WordPiece::Text(part) => {
                *pattern |= part.contains(['*', '?', '[', '{']);
                text.push_str(part);
            }
            WordPiece::SingleQuotedText(part) => text.push_str(part),
            WordPiece::EscapeSequence(part) => text.push_str(part.strip_prefix('\\')?),
            WordPiece::DoubleQuotedSequence(inner) => {
                // Inside double quotes a glob stays text.
                let mut quoted_pattern = false;
                pieces_text(inner, text, &mut quoted_pattern, vars)?;
            }
            WordPiece::ParameterExpansion(ParameterExpr::Parameter {
                parameter: Parameter::Named(name),
                indirect: false,
            }) => {
                let value = vars?.get(name)?;
                text.push_str(value);
            }
            WordPiece::GettextDoubleQuotedSequence(_)
            | WordPiece::AnsiCQuotedText(_)
            | WordPiece::TildeExpansion(_)
            | WordPiece::ParameterExpansion(_)
            | WordPiece::CommandSubstitution(_)
            | WordPiece::BackquotedCommandSubstitution(_)
            | WordPiece::ArithmeticExpression(_) => return None,
        }
    }
    Some(())
}
