//! Walks the parsed script and turns each command into a step.

use std::path::Path;

use brush_parser::ast::{
    AndOrList, Command, CommandPrefixOrSuffixItem, IoFileRedirectKind, IoFileRedirectTarget,
    IoHereDocument, IoRedirect, Pipeline, PipelineOperator, SeparatorOperator, SimpleCommand,
};
use brush_parser::word::{WordPiece, WordPieceWithSource};
use brush_parser::{Parser, ParserOptions};

use super::{CommandReading, CommandSummary, Intent, Link, ReadRange, Step, patch, recognise};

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
    CommandReading { steps, summary }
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

fn single_literal_cd(pipeline: &Pipeline) -> Option<String> {
    if pipeline.bang || pipeline.timed.is_some() || pipeline.seq.len() != 1 {
        return None;
    }
    let Command::Simple(simple) = &pipeline.seq[0] else {
        return None;
    };
    let simple = simple_command(simple)?;
    if simple.name != "cd" || simple.stdin.is_some() || simple.stdout.is_some() {
        return None;
    }
    let [arg] = simple.args.as_slice() else {
        return None;
    };
    let path = arg.literal()?;
    if path.is_empty() || path.starts_with('-') {
        return None;
    }
    Some(path.to_owned())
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

fn summarise_program(
    program: &brush_parser::ast::Program,
    dir: Option<&Path>,
) -> Option<CommandSummary> {
    let mut items = program
        .complete_commands
        .iter()
        .flat_map(|list| list.0.iter());
    let item = items.next()?;
    if items.next().is_some() || matches!(item.1, SeparatorOperator::Async) {
        return None;
    }
    let mut parts: Vec<(PipelineOperator, &Pipeline)> = item.0.iter().collect();
    let mut leading_cd: Option<String> = None;
    if parts.len() >= 2
        && parts[1].0 == PipelineOperator::And
        && let Some(dir_path) = single_literal_cd(parts[0].1)
    {
        leading_cd = Some(dir_path);
        parts.remove(0);
    }
    if parts.len() >= 2
        && parts
            .last()
            .is_some_and(|(op, pipe)| *op == PipelineOperator::Or && is_noop_fallback(pipe))
    {
        parts.pop();
    }
    if parts.len() != 1 {
        return None;
    }
    summarise_pipeline(parts[0].1, leading_cd.as_deref(), dir)
}

fn summarise_pipeline(
    pipeline: &Pipeline,
    leading_cd: Option<&str>,
    dir: Option<&Path>,
) -> Option<CommandSummary> {
    if pipeline.bang || pipeline.timed.is_some() {
        return None;
    }
    let stages: Vec<Simple> = pipeline
        .seq
        .iter()
        .map(|command| match command {
            Command::Simple(simple) => simple_command(simple),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    if stages.is_empty() {
        return None;
    }
    if stages.len() == 2
        && leading_cd.is_none()
        && let Some(matched) = piped_edit(&stages[0], &stages[1], dir)
    {
        let PipedEdit::Recognised(mut intents) = matched else {
            return None;
        };
        if intents.len() != 1 {
            return None;
        }
        return Some(CommandSummary::new(intents.pop()?));
    }
    let first = &stages[0];
    let mut intents = recognise::recognise(
        &first.name,
        &first.args,
        first.stdin.as_deref(),
        first.stdout.as_ref(),
        dir,
    )?;
    if intents.len() != 1 {
        return None;
    }
    let mut intent = intents.pop()?;
    if stages.len() == 1 {
        if leading_cd.is_some() && matches!(intent, Intent::Edit { .. } | Intent::Tasks { .. }) {
            return None;
        }
        return Some(CommandSummary::new(apply_leading_cd(intent, leading_cd)));
    }
    if matches!(
        intent,
        Intent::Edit { .. } | Intent::Tasks { .. } | Intent::Unknown { .. }
    ) {
        return None;
    }
    intent = apply_leading_cd(intent, leading_cd);
    let mut refined_read = false;
    for stage in &stages[1..] {
        let filter = recognise::stdin_filter(
            &stage.name,
            &stage.args,
            stage.stdin.as_deref(),
            stage.stdout.as_ref(),
        )?;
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
    Some(CommandSummary::new(intent))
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
    let name = match resolve(&command.word_or_name.as_ref()?.value) {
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
            CommandPrefixOrSuffixItem::Word(word) => args.push(resolve(&word.value)),
            CommandPrefixOrSuffixItem::IoRedirect(redirect) => match redirect_effect(redirect)? {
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
            },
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
fn redirect_effect(redirect: &IoRedirect) -> Option<Redirect> {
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
            match resolve(&word.value) {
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
        ) if resolve(&word.value).literal() == Some("/dev/null") => Some(Redirect::Ignored),
        // Standard output (`>` / `>|` / `>>`) to a literal file path.
        IoRedirect::File(
            fd,
            kind @ (IoFileRedirectKind::Write
            | IoFileRedirectKind::Clobber
            | IoFileRedirectKind::Append),
            IoFileRedirectTarget::Filename(word),
        ) if fd.is_none() || *fd == Some(1) => {
            let Arg::Literal(path) = resolve(&word.value) else {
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
/// is not a literal.
fn resolve(word: &str) -> Arg {
    let Ok(pieces) = brush_parser::word::parse(word, &ParserOptions::default()) else {
        return Arg::Dynamic;
    };
    let mut text = String::new();
    let mut pattern = false;
    match pieces_text(&pieces, &mut text, &mut pattern) {
        Some(()) if pattern => Arg::Pattern,
        Some(()) => Arg::Literal(text),
        None => Arg::Dynamic,
    }
}

fn pieces_text(
    pieces: &[WordPieceWithSource],
    text: &mut String,
    pattern: &mut bool,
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
                pieces_text(inner, text, &mut quoted_pattern)?;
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
