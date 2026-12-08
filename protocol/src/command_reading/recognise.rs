//! Maps a command name and its words to what it does.
//!
//! Every recogniser is strict: a flag it does not know, a word that is not
//! literal where it matters, or a shape it was not written for returns
//! `None`, and the command stays unknown.

use std::path::Path;

use super::shell::{Arg, OutputRedirect};
use super::{BuildTool, FileChange, FileEdit, Intent, ListTool, ReadRange, SearchTool, patch};

pub(super) fn recognise(
    name: &str,
    args: &[Arg],
    stdin: Option<&str>,
    stdout: Option<&OutputRedirect>,
    dir: Option<&Path>,
) -> Option<Vec<Intent>> {
    if name == "apply_patch" {
        return match (args, stdin, stdout) {
            ([], Some(text), None) => Some(vec![Intent::Edit {
                files: patch::parse(text, dir)?,
            }]),
            _ => None,
        };
    }
    if let Some(output) = stdout {
        return match name {
            "cat" => cat_write(args, stdin, output, dir),
            "echo" => echo_write(args, stdin, output, dir),
            "printf" => printf_write(args, stdin, output, dir),
            _ => None,
        };
    }
    if name == "tee" {
        return tee_write(args, stdin?, dir);
    }
    if stdin.is_some() {
        return None;
    }
    match name {
        "tasks" => tasks(args),
        "rm" => rm(args),
        "cat" => cat(args),
        "head" => head_or_tail(args, true),
        "tail" => head_or_tail(args, false),
        "sed" => sed(args),
        "nl" => reads(&plain_paths(args)?, ReadRange::Whole),
        "rg" => search(args, SearchTool::Rg),
        "grep" => search(args, SearchTool::Grep),
        "fd" => search(args, SearchTool::Fd),
        "find" => find(args),
        "ls" => list(args, ListTool::Ls),
        "tree" => list(args, ListTool::Tree),
        "git" => git(args),
        "cargo" => build(args, BuildTool::Cargo),
        "bun" => build(args, BuildTool::Bun),
        "npm" => build(args, BuildTool::Npm),
        "uv" => build(args, BuildTool::Uv),
        "make" => build(args, BuildTool::Make),
        _ => None,
    }
}

/// Builds a single-file `Intent::Edit` for a stdout redirect write or append.
fn redirect_write(content: &str, output: &OutputRedirect, dir: Option<&Path>) -> Vec<Intent> {
    let (path, append) = match output {
        OutputRedirect::Write(path) => (path.clone(), false),
        OutputRedirect::Append(path) => (path.clone(), true),
    };
    vec![Intent::Edit {
        files: vec![patch::write_file(path, content, append, dir)],
    }]
}

/// `cat > <path> <<'EOF'`, `cat >> <path> <<'EOF'`, `cat > <path> <<< 'text'`.
fn cat_write(
    args: &[Arg],
    stdin: Option<&str>,
    output: &OutputRedirect,
    dir: Option<&Path>,
) -> Option<Vec<Intent>> {
    if !args.is_empty() {
        return None;
    }
    let text = stdin?;
    Some(redirect_write(text, output, dir))
}

/// `tee [-a|--append] <path>... <<'EOF'` or `<<< 'text'`.
fn tee_write(args: &[Arg], stdin: &str, dir: Option<&Path>) -> Option<Vec<Intent>> {
    let mut append = false;
    let mut rest_positional = false;
    let mut paths = Vec::new();
    for arg in args {
        let text = arg.literal()?;
        if !rest_positional && text == "--" {
            rest_positional = true;
        } else if !rest_positional && matches!(text, "-a" | "--append") {
            append = true;
        } else if (!rest_positional && text.starts_with('-')) || text.is_empty() {
            return None;
        } else {
            paths.push(text.to_owned());
        }
    }
    if paths.is_empty() {
        return None;
    }
    let files = paths
        .into_iter()
        .map(|path| patch::write_file(path, stdin, append, dir))
        .collect();
    Some(vec![Intent::Edit { files }])
}

/// `echo [-n] <literal>... > <path>` or `>> <path>`.
fn echo_write(
    args: &[Arg],
    stdin: Option<&str>,
    output: &OutputRedirect,
    dir: Option<&Path>,
) -> Option<Vec<Intent>> {
    if stdin.is_some() {
        return None;
    }
    let mut no_newline = false;
    let mut rest = args;
    while let Some((first, tail)) = rest.split_first() {
        let Some(text) = first.literal() else {
            break;
        };
        if let Some(flags) = text.strip_prefix('-')
            && !flags.is_empty()
            && flags.bytes().all(|b| matches!(b, b'n' | b'e' | b'E'))
        {
            // `-e` / `-E` escape interpretation varies by shell options; keep unknown.
            if flags.contains(['e', 'E']) {
                return None;
            }
            no_newline = true;
            rest = tail;
        } else {
            break;
        }
    }
    let mut content = String::new();
    for (index, arg) in rest.iter().enumerate() {
        let text = arg.literal()?;
        if index > 0 {
            content.push(' ');
        }
        content.push_str(text);
    }
    if !no_newline {
        content.push('\n');
    }
    Some(redirect_write(&content, output, dir))
}

/// `printf <fmt> [<arg>...] > <path>` or `>> <path>` with strictly literal
/// format and arguments (`%s`, `%%`, `\n`, `\t`, `\r`, `\\`).
fn printf_write(
    args: &[Arg],
    stdin: Option<&str>,
    output: &OutputRedirect,
    dir: Option<&Path>,
) -> Option<Vec<Intent>> {
    if stdin.is_some() {
        return None;
    }
    let content = render_printf(args)?;
    Some(redirect_write(&content, output, dir))
}

/// Evaluates a strictly literal `printf` invocation supporting `%s`, `%%`,
/// `\n`, `\t`, `\r`, and `\\`. Any other flag, specifier, or escape returns
/// `None`.
fn render_printf(args: &[Arg]) -> Option<String> {
    enum Token {
        Literal(String),
        StringSlot,
    }

    let args = match args.split_first() {
        Some((first, rest)) if first.literal() == Some("--") => rest,
        Some((first, _)) if first.literal()?.starts_with('-') => return None,
        _ => args,
    };
    let (format_arg, value_args) = args.split_first()?;
    let format = format_arg.literal()?;
    let values: Vec<&str> = value_args
        .iter()
        .map(Arg::literal)
        .collect::<Option<Vec<_>>>()?;

    let mut tokens = Vec::new();
    let mut literal = String::new();
    let mut slots = 0usize;
    let mut chars = format.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next()? {
                'n' => literal.push('\n'),
                't' => literal.push('\t'),
                'r' => literal.push('\r'),
                '\\' => literal.push('\\'),
                _ => return None,
            },
            '%' => match chars.next()? {
                '%' => literal.push('%'),
                's' => {
                    if !literal.is_empty() {
                        tokens.push(Token::Literal(std::mem::take(&mut literal)));
                    }
                    tokens.push(Token::StringSlot);
                    slots += 1;
                }
                _ => return None,
            },
            other => literal.push(other),
        }
    }
    if !literal.is_empty() {
        tokens.push(Token::Literal(literal));
    }

    if slots == 0 {
        if !values.is_empty() {
            return None;
        }
        let mut out = String::new();
        for token in &tokens {
            if let Token::Literal(text) = token {
                out.push_str(text);
            }
        }
        return Some(out);
    }

    if values.is_empty() || !values.len().is_multiple_of(slots) {
        return None;
    }
    let mut out = String::new();
    for chunk in values.chunks_exact(slots) {
        let mut slot_index = 0;
        for token in &tokens {
            match token {
                Token::Literal(text) => out.push_str(text),
                Token::StringSlot => {
                    out.push_str(chunk[slot_index]);
                    slot_index += 1;
                }
            }
        }
    }
    Some(out)
}

/// `rm [-f|-r|-rf|-fr|-R|-v|--force|--recursive|--verbose|--] <literal_path>...`.
fn rm(args: &[Arg]) -> Option<Vec<Intent>> {
    let flags = Flags {
        short: "frRv",
        short_value: "",
        long: &["force", "recursive", "verbose"],
        long_value: &[],
        short_pattern: None,
        long_pattern: None,
    };
    let walked = walk(args, &flags)?;
    let paths = literals(&walked.positionals)?;
    if paths.is_empty() || paths.iter().any(String::is_empty) {
        return None;
    }
    let files = paths
        .into_iter()
        .map(|path| FileEdit {
            path,
            change: FileChange::Delete,
        })
        .collect();
    Some(vec![Intent::Edit { files }])
}

/// `tasks <edit>`: literal words that name an operation which edits the file.
fn tasks(args: &[Arg]) -> Option<Vec<Intent>> {
    let args = args
        .iter()
        .map(|arg| arg.literal().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    match may_tasks::edit::parse(&args).ok()? {
        may_tasks::edit::Op::List => None,
        _ => Some(vec![Intent::Tasks { args }]),
    }
}

fn reads(paths: &[String], range: ReadRange) -> Option<Vec<Intent>> {
    (!paths.is_empty()).then(|| {
        paths
            .iter()
            .map(|path| Intent::Read {
                path: path.clone(),
                range,
            })
            .collect()
    })
}

/// Literal words, none of them a flag.
fn plain_paths(args: &[Arg]) -> Option<Vec<String>> {
    args.iter()
        .map(|arg| {
            arg.literal()
                .filter(|text| !text.starts_with('-') && !text.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

fn cat(args: &[Arg]) -> Option<Vec<Intent>> {
    let rest = match args.split_first() {
        Some((first, rest)) if first.literal() == Some("-n") => rest,
        _ => args,
    };
    reads(&plain_paths(rest)?, ReadRange::Whole)
}

fn count(text: &str) -> Option<u64> {
    (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

fn head_or_tail(args: &[Arg], head: bool) -> Option<Vec<Intent>> {
    let mut lines = 10;
    let mut paths = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let text = arg.literal()?;
        if text == "-n" {
            lines = count(iter.next()?.literal()?)?;
        } else if let Some(value) = text.strip_prefix("--lines=") {
            lines = count(value)?;
        } else if let Some(value) = text.strip_prefix("-n") {
            lines = count(value)?;
        } else if let Some(value) = text.strip_prefix('-').filter(|v| !v.is_empty()) {
            lines = count(value)?;
        } else {
            paths.push(text.to_owned());
        }
    }
    let range = if head {
        ReadRange::Head { lines }
    } else {
        ReadRange::Tail { lines }
    };
    reads(&paths, range)
}

/// `sed -n 'A,Bp' file...` and `sed -n 'Ap' file...`.
fn sed(args: &[Arg]) -> Option<Vec<Intent>> {
    let [flag, script, files @ ..] = args else {
        return None;
    };
    if flag.literal()? != "-n" {
        return None;
    }
    let body = script.literal()?.strip_suffix('p')?;
    let (start, end) = if let Some((start, end)) = body.split_once(',') {
        (count(start)?, count(end)?)
    } else {
        let line = count(body)?;
        (line, line)
    };
    if start == 0 || end < start {
        return None;
    }
    reads(&plain_paths(files)?, ReadRange::Lines { start, end })
}

/// A verified read-only pipeline stage that only reads standard input and
/// shapes or filters it without touching files or running subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StdinFilter {
    /// `head`, `tail` or `sed -n` slicing standard input to a known line range.
    Slice(ReadRange),
    /// `rg` or `grep` filtering standard input with no file paths.
    Search {
        tool: SearchTool,
        pattern: Option<String>,
    },
    /// Any other verified read-only stdin filter (`wc`, `sort`, `uniq`, `nl`,
    /// `cat -n`, `cut`, `tr`, `jq`, byte/offset `head`/`tail`).
    Transform,
}

/// Recognises a pipeline stage that strictly filters standard input without
/// reading files, writing files, or executing other commands.
pub(super) fn stdin_filter(
    name: &str,
    args: &[Arg],
    stdin: Option<&str>,
    stdout: Option<&OutputRedirect>,
) -> Option<StdinFilter> {
    if stdin.is_some() || stdout.is_some() {
        return None;
    }
    match name {
        "head" => head_or_tail_filter(args, true),
        "tail" => head_or_tail_filter(args, false),
        "sed" => sed_filter(args),
        "rg" => search_filter(args, SearchTool::Rg),
        "grep" => search_filter(args, SearchTool::Grep),
        "wc" => wc_filter(args),
        "sort" => sort_filter(args),
        "uniq" => uniq_filter(args),
        "nl" => nl_filter(args),
        "cat" => cat_filter(args),
        "cut" => cut_filter(args),
        "tr" => tr_filter(args),
        "jq" => jq_filter(args),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SliceSpec {
    Count(u64),
    Offset,
}

fn head_or_tail_filter(args: &[Arg], head: bool) -> Option<StdinFilter> {
    let mut lines: Option<u64> = Some(10);
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let text = arg.literal()?;
        if text == "-" || matches!(text, "-q" | "--quiet" | "--silent" | "-v" | "--verbose") {
            continue;
        }
        if text == "-n" || text == "--lines" {
            let value = iter.next()?.literal()?;
            lines = match parse_slice_spec(value)? {
                SliceSpec::Count(n) => Some(n),
                SliceSpec::Offset => None,
            };
        } else if let Some(value) = text
            .strip_prefix("--lines=")
            .or_else(|| text.strip_prefix("-n"))
        {
            lines = match parse_slice_spec(value)? {
                SliceSpec::Count(n) => Some(n),
                SliceSpec::Offset => None,
            };
        } else if text == "-c" || text == "--bytes" {
            let value = iter.next()?.literal()?;
            parse_slice_spec(value)?;
            lines = None;
        } else if let Some(value) = text
            .strip_prefix("--bytes=")
            .or_else(|| text.strip_prefix("-c"))
        {
            parse_slice_spec(value)?;
            lines = None;
        } else {
            // A positional argument names a file, not stdin.
            let value = text.strip_prefix('-').filter(|v| !v.is_empty())?;
            lines = Some(count(value)?);
        }
    }
    Some(match lines {
        Some(lines) if head => StdinFilter::Slice(ReadRange::Head { lines }),
        Some(lines) => StdinFilter::Slice(ReadRange::Tail { lines }),
        None => StdinFilter::Transform,
    })
}

/// Parses a `head`/`tail` numeric count: plain digits return `SliceSpec::Count`,
/// signed offsets (`+N`, `-N`) return `SliceSpec::Offset`.
fn parse_slice_spec(value: &str) -> Option<SliceSpec> {
    if let Some(rest) = value.strip_prefix('+').or_else(|| value.strip_prefix('-')) {
        count(rest)?;
        return Some(SliceSpec::Offset);
    }
    Some(SliceSpec::Count(count(value)?))
}

fn sed_filter(args: &[Arg]) -> Option<StdinFilter> {
    let [flag, script] = args else {
        return None;
    };
    if flag.literal()? != "-n" {
        return None;
    }
    let body = script.literal()?.strip_suffix('p')?;
    let (start, end) = if let Some((start, end)) = body.split_once(',') {
        (count(start)?, count(end)?)
    } else {
        let line = count(body)?;
        (line, line)
    };
    if start == 0 || end < start {
        return None;
    }
    Some(StdinFilter::Slice(ReadRange::Lines { start, end }))
}

fn search_filter(args: &[Arg], tool: SearchTool) -> Option<StdinFilter> {
    let intents = search(args, tool)?;
    let [
        Intent::Search {
            tool,
            pattern,
            paths,
        },
    ] = intents.as_slice()
    else {
        return None;
    };
    if !paths.is_empty() {
        return None;
    }
    Some(StdinFilter::Search {
        tool: *tool,
        pattern: pattern.clone(),
    })
}

fn no_positional_files(walked: &Walk<'_>) -> bool {
    walked
        .positionals
        .iter()
        .all(|arg| arg.literal() == Some("-"))
}

fn wc_filter(args: &[Arg]) -> Option<StdinFilter> {
    let flags = Flags {
        short: "lwcmL",
        short_value: "",
        long: &["lines", "words", "chars", "bytes", "max-line-length"],
        long_value: &[],
        short_pattern: None,
        long_pattern: None,
    };
    let walked = walk(args, &flags)?;
    no_positional_files(&walked).then_some(StdinFilter::Transform)
}

fn sort_filter(args: &[Arg]) -> Option<StdinFilter> {
    // Excludes `-o` / `--output` so `sort` never writes a file.
    let flags = Flags {
        short: "rnufhVbdisgMz",
        short_value: "kt",
        long: &[
            "reverse",
            "numeric-sort",
            "unique",
            "ignore-case",
            "human-numeric-sort",
            "version-sort",
            "ignore-leading-blanks",
            "dictionary-order",
            "stable",
            "general-numeric-sort",
            "zero-terminated",
        ],
        long_value: &["key", "field-separator"],
        short_pattern: None,
        long_pattern: None,
    };
    let walked = walk(args, &flags)?;
    no_positional_files(&walked).then_some(StdinFilter::Transform)
}

fn uniq_filter(args: &[Arg]) -> Option<StdinFilter> {
    let flags = Flags {
        short: "cdDuiz",
        short_value: "fsw",
        long: &[
            "count",
            "repeated",
            "all-repeated",
            "unique",
            "ignore-case",
            "zero-terminated",
        ],
        long_value: &["skip-fields", "skip-chars", "check-chars"],
        short_pattern: None,
        long_pattern: None,
    };
    let walked = walk(args, &flags)?;
    no_positional_files(&walked).then_some(StdinFilter::Transform)
}

fn nl_filter(args: &[Arg]) -> Option<StdinFilter> {
    let flags = Flags {
        short: "",
        short_value: "bnsvwi",
        long: &[],
        long_value: &[
            "body-numbering",
            "number-format",
            "number-separator",
            "starting-line-number",
            "number-width",
            "line-increment",
        ],
        short_pattern: None,
        long_pattern: None,
    };
    let walked = walk(args, &flags)?;
    no_positional_files(&walked).then_some(StdinFilter::Transform)
}

fn cat_filter(args: &[Arg]) -> Option<StdinFilter> {
    let flags = Flags {
        short: "nbsAvetET",
        short_value: "",
        long: &[
            "number",
            "number-nonblank",
            "squeeze-blank",
            "show-all",
            "show-ends",
            "show-tabs",
            "show-nonprinting",
        ],
        long_value: &[],
        short_pattern: None,
        long_pattern: None,
    };
    let walked = walk(args, &flags)?;
    no_positional_files(&walked).then_some(StdinFilter::Transform)
}

fn cut_filter(args: &[Arg]) -> Option<StdinFilter> {
    let flags = Flags {
        short: "sz",
        short_value: "fdcb",
        long: &["only-delimited", "complement", "zero-terminated"],
        long_value: &[
            "fields",
            "delimiter",
            "characters",
            "bytes",
            "output-delimiter",
        ],
        short_pattern: None,
        long_pattern: None,
    };
    let walked = walk(args, &flags)?;
    no_positional_files(&walked).then_some(StdinFilter::Transform)
}

fn tr_filter(args: &[Arg]) -> Option<StdinFilter> {
    let flags = Flags {
        short: "dscCt",
        short_value: "",
        long: &["delete", "squeeze-repeats", "complement", "truncate-set1"],
        long_value: &[],
        short_pattern: None,
        long_pattern: None,
    };
    let walked = walk(args, &flags)?;
    let sets = literals(&walked.positionals)?;
    ((1..=2).contains(&sets.len())).then_some(StdinFilter::Transform)
}

fn jq_filter(args: &[Arg]) -> Option<StdinFilter> {
    let flags = Flags {
        short: "rcSsenMCRa",
        short_value: "",
        long: &[
            "raw-output",
            "compact-output",
            "sort-keys",
            "slurp",
            "exit-status",
            "null-input",
            "monochrome-output",
            "color-output",
            "raw-input",
            "ascii-output",
        ],
        long_value: &[],
        short_pattern: None,
        long_pattern: None,
    };
    let walked = walk(args, &flags)?;
    let positionals = literals(&walked.positionals)?;
    // Exactly one positional filter expression means `jq` reads stdin only.
    (positionals.len() == 1).then_some(StdinFilter::Transform)
}

/// The flags one program accepts.
struct Flags {
    short: &'static str,
    short_value: &'static str,
    long: &'static [&'static str],
    long_value: &'static [&'static str],
    /// The short flag whose value is the pattern.
    short_pattern: Option<char>,
    /// The long flag whose value is the pattern.
    long_pattern: Option<&'static str>,
}

struct Walk<'a> {
    positionals: Vec<&'a Arg>,
    flag_patterns: Vec<String>,
    /// Whether the long flag `--files` was given.
    files_only: bool,
}

fn walk<'a>(args: &'a [Arg], flags: &Flags) -> Option<Walk<'a>> {
    let mut out = Walk {
        positionals: Vec::new(),
        flag_patterns: Vec::new(),
        files_only: false,
    };
    let mut iter = args.iter();
    let mut rest_positional = false;
    while let Some(arg) = iter.next() {
        let Some(text) = arg.literal() else {
            out.positionals.push(arg);
            continue;
        };
        if rest_positional || text == "-" || !text.starts_with('-') {
            out.positionals.push(arg);
        } else if text == "--" {
            rest_positional = true;
        } else if let Some(long) = text.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (long, None),
            };
            if flags.long_pattern == Some(name) {
                let value = match inline {
                    Some(value) => value,
                    None => iter.next()?.literal()?.to_owned(),
                };
                out.flag_patterns.push(value);
            } else if flags.long_value.contains(&name) {
                if inline.is_none() {
                    iter.next()?.literal()?;
                }
            } else if flags.long.contains(&name) && inline.is_none() {
                out.files_only |= name == "files";
            } else {
                return None;
            }
        } else {
            let cluster = &text[1..];
            for (offset, flag) in cluster.char_indices() {
                if flags.short_pattern == Some(flag) || flags.short_value.contains(flag) {
                    let tail = &cluster[offset + flag.len_utf8()..];
                    let value = if tail.is_empty() {
                        iter.next()?.literal()?.to_owned()
                    } else {
                        tail.to_owned()
                    };
                    if flags.short_pattern == Some(flag) {
                        out.flag_patterns.push(value);
                    }
                    break;
                } else if !flags.short.contains(flag) {
                    return None;
                }
            }
        }
    }
    Some(out)
}

fn literals(args: &[&Arg]) -> Option<Vec<String>> {
    args.iter()
        .map(|arg| arg.literal().map(str::to_owned))
        .collect()
}

fn search(args: &[Arg], tool: SearchTool) -> Option<Vec<Intent>> {
    let flags = match tool {
        SearchTool::Rg => Flags {
            short: "nilwFSsvcHuNaoUqIhL",
            short_value: "gtTABCmjM",
            long: &[
                "hidden",
                "no-heading",
                "heading",
                "files",
                "ignore-case",
                "smart-case",
                "line-number",
                "files-with-matches",
                "files-without-match",
                "fixed-strings",
                "word-regexp",
                "no-ignore",
                "count",
                "invert-match",
                "follow",
                "with-filename",
                "no-filename",
                "only-matching",
                "quiet",
                "multiline",
                "pcre2",
                "trim",
                "vimgrep",
                "json",
            ],
            long_value: &[
                "glob",
                "type",
                "type-not",
                "after-context",
                "before-context",
                "context",
                "max-count",
                "threads",
                "max-depth",
                "max-columns",
                "color",
                "sort",
                "sortr",
            ],
            short_pattern: Some('e'),
            long_pattern: Some("regexp"),
        },
        SearchTool::Grep => Flags {
            short: "rRnilwFEGvcHhsoIaPqL",
            short_value: "ABCm",
            long: &[
                "recursive",
                "line-number",
                "ignore-case",
                "files-with-matches",
                "files-without-match",
                "word-regexp",
                "fixed-strings",
                "extended-regexp",
                "basic-regexp",
                "invert-match",
                "count",
                "with-filename",
                "no-filename",
                "no-messages",
                "only-matching",
                "quiet",
                "silent",
            ],
            long_value: &[
                "include",
                "exclude",
                "exclude-dir",
                "max-count",
                "color",
                "colour",
            ],
            short_pattern: Some('e'),
            long_pattern: Some("regexp"),
        },
        SearchTool::Fd => Flags {
            short: "HIiasLu",
            short_value: "tefdE",
            long: &[
                "hidden",
                "no-ignore",
                "ignore-case",
                "case-sensitive",
                "follow",
            ],
            long_value: &["type", "extension", "exclude", "max-depth"],
            short_pattern: None,
            long_pattern: None,
        },
        SearchTool::Find => return None,
    };
    let walked = walk(args, &flags)?;
    let mut positionals = walked.positionals.as_slice();
    let pattern = if walked.files_only {
        None
    } else if !walked.flag_patterns.is_empty() {
        Some(walked.flag_patterns.join(" | "))
    } else if let Some((first, rest)) = positionals.split_first() {
        positionals = rest;
        Some(first.literal()?.to_owned())
    } else if tool == SearchTool::Fd {
        None
    } else {
        // `grep` and `rg` without a pattern read standard input.
        return None;
    };
    Some(vec![Intent::Search {
        tool,
        pattern,
        paths: literals(positionals)?,
    }])
}

/// `find PATH... [-name P] [-type T] [-maxdepth N]`; every other predicate,
/// `-exec` and `-delete` above all, leaves the command unknown.
fn find(args: &[Arg]) -> Option<Vec<Intent>> {
    let split = args
        .iter()
        .position(|arg| {
            arg.literal()
                .is_none_or(|text| text.starts_with(['-', '(', '!']))
        })
        .unwrap_or(args.len());
    let (paths, predicates) = args.split_at(split);
    let paths = plain_paths(paths)?;
    let mut pattern = None;
    let mut iter = predicates.iter();
    while let Some(predicate) = iter.next() {
        let value = iter.next()?.literal()?;
        match predicate.literal()? {
            "-name" | "-iname" | "-path" | "-ipath" => {
                if pattern.replace(value.to_owned()).is_some() {
                    return None;
                }
            }
            "-type" => {
                if !matches!(value, "f" | "d" | "l") {
                    return None;
                }
            }
            "-maxdepth" | "-mindepth" => {
                count(value)?;
            }
            _ => return None,
        }
    }
    Some(vec![Intent::Search {
        tool: SearchTool::Find,
        pattern,
        paths,
    }])
}

fn list(args: &[Arg], tool: ListTool) -> Option<Vec<Intent>> {
    let flags = match tool {
        ListTool::Ls => Flags {
            short: "alhRFtrSdA1iLpkcs",
            short_value: "",
            long: &[],
            long_value: &[],
            short_pattern: None,
            long_pattern: None,
        },
        ListTool::Tree => Flags {
            short: "aCdfFhi",
            short_value: "LI",
            long: &[],
            long_value: &[],
            short_pattern: None,
            long_pattern: None,
        },
    };
    let walked = walk(args, &flags)?;
    Some(vec![Intent::List {
        tool,
        paths: literals(&walked.positionals)?,
    }])
}

fn git(args: &[Arg]) -> Option<Vec<Intent>> {
    let mut rest = args;
    loop {
        match rest {
            [flag, value, tail @ ..]
                if matches!(
                    flag.literal(),
                    Some("-C" | "-c" | "--git-dir" | "--work-tree")
                ) =>
            {
                value.literal()?;
                rest = tail;
            }
            [flag, tail @ ..]
                if matches!(
                    flag.literal(),
                    Some("--no-pager" | "-P" | "--paginate" | "-p")
                ) =>
            {
                rest = tail;
            }
            [flag, tail @ ..]
                if flag.literal().is_some_and(|text| {
                    text.starts_with("--git-dir=") || text.starts_with("--work-tree=")
                }) =>
            {
                rest = tail;
            }
            _ => break,
        }
    }
    let subcommand = match rest.first() {
        None => None,
        Some(first) => Some(
            first
                .literal()
                .filter(|text| !text.starts_with('-'))?
                .to_owned(),
        ),
    };
    Some(vec![Intent::Git { subcommand }])
}

/// Two-level subcommand CLIs (`gh pr view`, `tailscale serve status`).
const TWO_LEVEL_SUBCOMMANDS: &[&str] = &["gh", "glab", "tailscale", "wrangler", "xcodebuild"];

/// Single-level subcommand CLIs (May IPC commands and common dev CLIs).
const SUBCOMMAND_CLIS: &[&str] = &[
    // May IPC commands
    "issue",
    "pr",
    "session",
    "repo",
    "ci",
    "browser",
    "subagent",
    "explore",
    "ask_user",
    "withdraw_ask_user",
    "board",
    "sidekick",
    "debug",
    "tui",
    "computer",
    "serve",
    "tunnel",
    "pipe",
    "task",
    "models",
    "ask",
    "imagine",
    "btw",
    "agent",
    "request_workspace",
    "register-skills",
    "global-rules",
    "webfetch",
    // Common developer & system CLIs
    "stow",
    "rustup",
    "pnpm",
    "yarn",
    "npx",
    "bunx",
    "go",
    "pip",
    "pip3",
    "docker",
    "podman",
    "kubectl",
    "helm",
    "terraform",
    "brew",
    "adb",
    "xcrun",
    "just",
    "systemctl",
    "launchctl",
    "pr-merge",
    "ci-errors",
    "device-lock",
];

/// Flat commands where the first non-flag word is usually a file or target
/// rather than a subcommand verb.
const FLAT_CLIS: &[&str] = &[
    "search",
    "rag",
    "edit",
    "rustc",
    "rustfmt",
    "tsc",
    "eslint",
    "prettier",
    "biome",
    "oxlint",
    "vitest",
    "jest",
    "playwright",
    "node",
    "deno",
    "tsx",
    "python",
    "python3",
    "pytest",
    "ruff",
    "mypy",
    "curl",
    "wget",
    "jq",
    "wc",
    "stat",
    "file",
    "diff",
    "cmp",
    "comm",
    "cp",
    "mv",
    "mkdir",
    "touch",
    "chmod",
    "ln",
    "tar",
    "zip",
    "unzip",
    "gzip",
    "ssh",
    "scp",
    "rsync",
    "ps",
    "pgrep",
    "lsof",
    "kill",
    "which",
    "uname",
    "sw_vers",
    "disk-free",
    "df",
    "du",
    "swift",
    "clang",
    "gcc",
    "cmake",
    "ninja",
    "sqlite3",
    "psql",
    "perl",
];

/// Additional command recogniser used only for whole-command summaries (never
/// for strict policy `steps`): covers May's own IPC commands and high-frequency
/// developer/system CLIs so 90%+ of real terminal calls extract intent locally.
pub(super) fn recognise_summary_command(
    name: &str,
    args: &[Arg],
    stdin: Option<&str>,
    stdout: Option<&OutputRedirect>,
    dir: Option<&Path>,
) -> Option<Intent> {
    if let Some(mut intents) = recognise(name, args, stdin, stdout, dir) {
        if intents.len() == 1 {
            return intents.pop();
        }
        if intents.len() > 1 && intents.iter().all(|i| matches!(i, Intent::Read { .. })) {
            // Multiple files read in one command (e.g. `cat a b`): keep the first
            // intent and let the caller's multi-read formatter handle counts, or
            // return a clean summary via Command.
            return intents.into_iter().next();
        }
    }
    if stdout.is_some() {
        return None;
    }

    let first_word = |slice: &[Arg]| -> Option<(usize, String)> {
        for (idx, arg) in slice.iter().enumerate() {
            if let Some(lit) = arg.literal()
                && !lit.is_empty()
                && !lit.starts_with('-')
            {
                return Some((idx, lit.to_owned()));
            }
        }
        None
    };

    if TWO_LEVEL_SUBCOMMANDS.contains(&name) {
        let first = first_word(args);
        let (subcommand, detail) = match first {
            Some((idx, sub)) => {
                let second = first_word(&args[idx + 1..]).map(|(_, word)| word);
                (Some(sub), second)
            }
            None => (None, None),
        };
        return Some(Intent::Command {
            program: name.to_owned(),
            subcommand,
            detail,
        });
    }

    if SUBCOMMAND_CLIS.contains(&name) {
        let subcommand = first_word(args).map(|(_, word)| word);
        return Some(Intent::Command {
            program: name.to_owned(),
            subcommand,
            detail: None,
        });
    }

    if FLAT_CLIS.contains(&name) {
        return Some(Intent::Command {
            program: name.to_owned(),
            subcommand: None,
            detail: None,
        });
    }

    None
}

fn build(args: &[Arg], tool: BuildTool) -> Option<Vec<Intent>> {
    if tool == BuildTool::Make {
        let target = match args {
            [] => None,
            [only] => Some(only.literal().filter(|t| !t.starts_with('-'))?.to_owned()),
            _ => return None,
        };
        return Some(vec![Intent::Build {
            tool,
            subcommand: None,
            target,
        }]);
    }
    let rest = match args.split_first() {
        Some((toolchain, rest))
            if tool == BuildTool::Cargo
                && toolchain.literal().is_some_and(|t| t.starts_with('+')) =>
        {
            rest
        }
        _ => args,
    };
    let subcommand = match rest.first() {
        None => None,
        Some(first) => Some(first.literal()?.to_owned()),
    }
    .filter(|text| !text.starts_with('-'));
    let target = match (tool, subcommand.as_deref(), rest.get(1)) {
        (BuildTool::Npm | BuildTool::Bun, Some("run"), Some(script)) => script
            .literal()
            .filter(|text| !text.starts_with('-'))
            .map(str::to_owned),
        _ => None,
    };
    Some(vec![Intent::Build {
        tool,
        subcommand,
        target,
    }])
}
