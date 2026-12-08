use super::*;

fn intents(script: &str) -> Vec<Intent> {
    CommandReading::of(script)
        .steps
        .into_iter()
        .map(|step| step.intent)
        .collect()
}

fn unknown(source: &str) -> Intent {
    Intent::Unknown {
        source: source.to_owned(),
    }
}

fn read(path: &str, range: ReadRange) -> Intent {
    Intent::Read {
        path: path.to_owned(),
        range,
    }
}

#[test]
fn an_apply_patch_heredoc_reads_as_an_edit_before_it_runs() {
    let script = "apply_patch <<'PATCH'\n*** Begin Patch\n*** Update File: src/a.rs\n@@\n-old\n+new\n*** Add File: b.txt\n+x\n*** End Patch\nPATCH\n";
    let reading = CommandReading::of(script);
    assert_eq!(reading.steps.len(), 1);
    let Intent::Edit { files } = &reading.steps[0].intent else {
        panic!("edit expected, got {:?}", reading.steps[0].intent);
    };
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].path, "src/a.rs");
    assert_eq!(files[1].path, "b.txt");
    assert_eq!(reading.steps[0].line, "Edit 2 files");
}

#[test]
fn a_patch_piped_from_cat_reads_as_one_edit() {
    let script = "cat <<'EOF' | apply_patch\n*** Begin Patch\n*** Delete File: gone.txt\n*** End Patch\nEOF\n";
    let reading = CommandReading::of(script);
    assert_eq!(reading.steps.len(), 1);
    assert!(matches!(&reading.steps[0].intent, Intent::Edit { files } if files.len() == 1));
    assert_eq!(reading.steps[0].line, "Delete gone.txt");
}

#[test]
fn an_unquoted_heredoc_with_expansion_is_unknown() {
    let script =
        "apply_patch <<EOF\n*** Begin Patch\n*** Add File: a\n+$HOME\n*** End Patch\nEOF\n";
    assert!(matches!(intents(script)[..], [Intent::Unknown { .. }]));
}

#[test]
fn a_malformed_patch_is_unknown() {
    let script = "apply_patch <<'EOF'\nnot a patch\nEOF\n";
    assert!(matches!(intents(script)[..], [Intent::Unknown { .. }]));
}

#[test]
fn reads_are_recognised_with_their_range() {
    assert_eq!(intents("cat a.rs"), [read("a.rs", ReadRange::Whole)]);
    assert_eq!(
        intents("cat a.rs b.rs"),
        [
            read("a.rs", ReadRange::Whole),
            read("b.rs", ReadRange::Whole)
        ]
    );
    assert_eq!(
        intents("head -n 20 src/lib.rs"),
        [read("src/lib.rs", ReadRange::Head { lines: 20 })]
    );
    assert_eq!(
        intents("head -5 a"),
        [read("a", ReadRange::Head { lines: 5 })]
    );
    assert_eq!(
        intents("tail -n20 log.txt"),
        [read("log.txt", ReadRange::Tail { lines: 20 })]
    );
    assert_eq!(
        intents("sed -n '10,40p' src/x.rs"),
        [read("src/x.rs", ReadRange::Lines { start: 10, end: 40 })]
    );
    assert_eq!(intents("nl a.txt"), [read("a.txt", ReadRange::Whole)]);
    assert_eq!(
        CommandReading::of("sed -n '10,40p' src/x.rs").steps[0].line,
        "Read lines 10 to 40 of src/x.rs"
    );
}

#[test]
fn searches_lists_and_builds_are_recognised() {
    assert_eq!(
        intents("rg -n \"fn main\" src"),
        [Intent::Search {
            tool: SearchTool::Rg,
            pattern: Some("fn main".into()),
            paths: vec!["src".into()],
        }]
    );
    assert_eq!(
        intents("grep -rn TODO ."),
        [Intent::Search {
            tool: SearchTool::Grep,
            pattern: Some("TODO".into()),
            paths: vec![".".into()],
        }]
    );
    assert_eq!(
        intents("fd -e rs main src"),
        [Intent::Search {
            tool: SearchTool::Fd,
            pattern: Some("main".into()),
            paths: vec!["src".into()],
        }]
    );
    assert_eq!(
        intents("find . -name '*.rs' -type f"),
        [Intent::Search {
            tool: SearchTool::Find,
            pattern: Some("*.rs".into()),
            paths: vec![".".into()],
        }]
    );
    assert_eq!(
        intents("ls -la src"),
        [Intent::List {
            tool: ListTool::Ls,
            paths: vec!["src".into()],
        }]
    );
    assert_eq!(
        intents("tree -L 2"),
        [Intent::List {
            tool: ListTool::Tree,
            paths: vec![],
        }]
    );
    assert_eq!(
        intents("git -C repo status --short"),
        [Intent::Git {
            subcommand: Some("status".into())
        }]
    );
    assert_eq!(
        intents("cargo test -p may"),
        [Intent::Build {
            tool: BuildTool::Cargo,
            subcommand: Some("test".into()),
            target: None,
        }]
    );
    assert_eq!(
        intents("bun run lint"),
        [Intent::Build {
            tool: BuildTool::Bun,
            subcommand: Some("run".into()),
            target: Some("lint".into()),
        }]
    );
    assert_eq!(
        CommandReading::of("cargo test").steps[0].line,
        "Run cargo test"
    );
    assert_eq!(
        CommandReading::of("rg foo src tests").steps[0].line,
        "Search for \"foo\" in src, tests"
    );
}

#[test]
fn a_pipeline_and_a_list_keep_their_parts_and_links() {
    let reading = CommandReading::of("rg -n foo src | head -20 && cargo test; ls");
    let links: Vec<Link> = reading.steps.iter().map(|step| step.link).collect();
    assert_eq!(links, [Link::Start, Link::Pipe, Link::And, Link::Then]);
    // `head` reads its input from the pipe, which May cannot see: unknown.
    assert_eq!(reading.steps[1].intent, unknown("head -20"));
    assert!(matches!(reading.steps[0].intent, Intent::Search { .. }));
    assert!(matches!(reading.steps[3].intent, Intent::List { .. }));
    // Build (`cargo test`) dominates the auxiliary search and listing.
    let summary = reading.summary().expect("build dominates search/list");
    assert_eq!(summary.line, "Run cargo test");
    assert!(summary.has_other_commands);
}

#[test]
fn an_or_list_is_linked_with_or() {
    let reading = CommandReading::of("cat a || cat b");
    assert_eq!(reading.steps[1].link, Link::Or);
}

#[test]
fn what_cannot_be_resolved_is_unknown_never_a_wrong_path() {
    for script in [
        "cat $FILE",
        "cat \"$HOME/a\"",
        "cat $(pwd)/a",
        "cat `pwd`/a",
        "cat src/*.rs",
        "cat ~/notes",
        "cat {a,b}",
        "cat $'a\\tb'",
        "FOO=1 cat a",
        "cat a > out",
        "rg $PATTERN src",
        "head -n $N a",
        "find . -delete",
        "find . -name a -exec rm {} ;",
        "sed -i s/a/b/ f",
        "sed -n 5,1p f",
    ] {
        let steps = intents(script);
        assert!(
            steps.iter().all(|i| matches!(i, Intent::Unknown { .. })),
            "{script} read as {steps:?}"
        );
    }
}

#[test]
fn quoting_is_removed_from_literals() {
    assert_eq!(
        intents("cat 'my file.txt' \"other file\" a\\ b"),
        [
            read("my file.txt", ReadRange::Whole),
            read("other file", ReadRange::Whole),
            read("a b", ReadRange::Whole),
        ]
    );
    // A glob in quotes is text, not an expansion.
    assert_eq!(intents("cat 'a*'"), [read("a*", ReadRange::Whole)]);
}

#[test]
fn output_redirects_to_nowhere_do_not_hide_a_command() {
    assert_eq!(
        intents("cargo test 2>&1 >/dev/null"),
        [Intent::Build {
            tool: BuildTool::Cargo,
            subcommand: Some("test".into()),
            target: None,
        }]
    );
}

#[test]
fn compound_commands_and_background_jobs_are_unknown() {
    assert!(matches!(
        intents("for f in a b; do cat $f; done")[..],
        [Intent::Unknown { .. }]
    ));
    assert!(matches!(intents("sleep 1 &")[..], [Intent::Unknown { .. }]));
    assert!(matches!(intents("echo hi")[..], [Intent::Unknown { .. }]));
}

#[test]
fn a_script_that_does_not_parse_is_one_unknown_step() {
    let reading = CommandReading::of("cat 'unterminated");
    assert_eq!(reading.steps.len(), 1);
    assert_eq!(reading.steps[0].intent, unknown("cat 'unterminated"));
    assert!(reading.summary.is_none());
}

#[test]
fn the_reading_serializes_for_the_wire() {
    let reading = CommandReading::of("cat a.rs");
    let json = serde_json::to_value(&reading).expect("serializes");
    assert_eq!(
        json["steps"][0]["intent"],
        serde_json::json!({"kind": "read", "path": "a.rs", "range": {"kind": "whole"}})
    );
    assert_eq!(json["steps"][0]["link"], "start");
    assert_eq!(json["steps"][0]["line"], "Read a.rs");
    assert_eq!(
        json["summary"]["intent"],
        serde_json::json!({"kind": "read", "path": "a.rs", "range": {"kind": "whole"}})
    );
    assert_eq!(json["summary"]["line"], "Read a.rs");
    let back: CommandReading = serde_json::from_value(json).expect("deserializes");
    assert_eq!(back, reading);

    // Legacy persisted readings without `summary` still deserialize cleanly.
    let legacy = serde_json::json!({
        "steps": [{
            "link": "start",
            "intent": {"kind": "read", "path": "a.rs", "range": {"kind": "whole"}},
            "line": "Read a.rs"
        }]
    });
    let from_legacy: CommandReading = serde_json::from_value(legacy).expect("legacy deserializes");
    assert!(from_legacy.summary.is_none());
}

#[test]
fn a_tasks_edit_reads_from_its_literal_arguments() {
    let reading = CommandReading::of("tasks start 2");
    assert_eq!(
        reading.steps[0].intent,
        Intent::Tasks {
            args: vec!["start".to_owned(), "2".to_owned()]
        }
    );
    assert_eq!(reading.steps[0].line, "Update tasks (start)");
    assert_eq!(reading.tasks_edits().count(), 1);
}

#[test]
fn a_tasks_listing_an_unknown_subcommand_or_a_computed_word_is_unknown() {
    for script in [
        "tasks list",
        "tasks frobnicate",
        "tasks start $ROW",
        "tasks",
    ] {
        assert!(
            matches!(intents(script)[..], [Intent::Unknown { .. }]),
            "{script} stays an ordinary command"
        );
    }
}

#[test]
fn cat_heredoc_and_herestring_writes_recognise_new_and_existing_files() {
    let script = "cat > notes.md <<'EOF'\n# Title\nbody\nEOF\n";
    let reading = CommandReading::of(script);
    assert_eq!(reading.steps.len(), 1);
    assert_eq!(reading.steps[0].line, "Create notes.md");
    assert!(reading.updates_files());
    let Intent::Edit { files } = &reading.steps[0].intent else {
        panic!("edit expected: {:?}", reading.steps[0].intent);
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "notes.md");
    assert_eq!(
        files[0].change,
        FileChange::Add {
            lines: vec![
                DiffLine {
                    op: DiffOp::Added,
                    text: "# Title".into(),
                    old: None,
                    new: Some(1),
                },
                DiffLine {
                    op: DiffOp::Added,
                    text: "body".into(),
                    old: None,
                    new: Some(2),
                },
            ],
        }
    );

    // Reversed redirect order (`cat <<'EOF' > path`) and here-string (`<<<`).
    let reversed = CommandReading::of("cat <<'EOF' > out.txt\nalpha\nEOF\n");
    assert_eq!(reversed.steps[0].line, "Create out.txt");
    let herestring = CommandReading::of("cat > single.txt <<< 'hello world'");
    assert_eq!(herestring.steps[0].line, "Create single.txt");
    let Intent::Edit { files } = &herestring.steps[0].intent else {
        panic!("edit expected");
    };
    assert_eq!(
        files[0].change,
        FileChange::Add {
            lines: vec![DiffLine {
                op: DiffOp::Added,
                text: "hello world".into(),
                old: None,
                new: Some(1),
            }],
        }
    );

    // Overwriting an existing file in `dir` produces real unified diff hunks.
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("notes.md"),
        "# Title\nold body\nkeep 1\nkeep 2\nkeep 3\nkeep 4\n",
    )
    .expect("write existing");
    let overwrite =
        "cat > notes.md <<'EOF'\n# Title\nnew body\nkeep 1\nkeep 2\nkeep 3\nkeep 4\nEOF\n";
    let located = CommandReading::of_in(overwrite, dir.path());
    assert_eq!(located.steps[0].line, "Edit notes.md");
    let Intent::Edit { files } = &located.steps[0].intent else {
        panic!("edit expected");
    };
    let FileChange::Update { moved_to, hunks } = &files[0].change else {
        panic!("update expected, got {:?}", files[0].change);
    };
    assert_eq!(moved_to, &None);
    assert_eq!(hunks.len(), 1);
    assert_eq!(
        hunks[0].lines,
        vec![
            DiffLine {
                op: DiffOp::Context,
                text: "# Title".into(),
                old: Some(1),
                new: Some(1),
            },
            DiffLine {
                op: DiffOp::Removed,
                text: "old body".into(),
                old: Some(2),
                new: None,
            },
            DiffLine {
                op: DiffOp::Added,
                text: "new body".into(),
                old: None,
                new: Some(2),
            },
            DiffLine {
                op: DiffOp::Context,
                text: "keep 1".into(),
                old: Some(3),
                new: Some(3),
            },
            DiffLine {
                op: DiffOp::Context,
                text: "keep 2".into(),
                old: Some(4),
                new: Some(4),
            },
            DiffLine {
                op: DiffOp::Context,
                text: "keep 3".into(),
                old: Some(5),
                new: Some(5),
            },
        ]
    );
}

#[test]
fn cat_append_and_tee_writes_diff_existing_files_and_support_multiple_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("log.txt"), "line 1\nline 2\n").expect("write");

    let append_reading = CommandReading::of_in("cat >> log.txt <<'EOF'\nline 3\nEOF\n", dir.path());
    assert_eq!(append_reading.steps[0].line, "Edit log.txt");
    let Intent::Edit { files } = &append_reading.steps[0].intent else {
        panic!("edit expected");
    };
    let FileChange::Update { hunks, .. } = &files[0].change else {
        panic!("update expected");
    };
    assert_eq!(
        hunks[0].lines,
        vec![
            DiffLine {
                op: DiffOp::Context,
                text: "line 1".into(),
                old: Some(1),
                new: Some(1),
            },
            DiffLine {
                op: DiffOp::Context,
                text: "line 2".into(),
                old: Some(2),
                new: Some(2),
            },
            DiffLine {
                op: DiffOp::Added,
                text: "line 3".into(),
                old: None,
                new: Some(3),
            },
        ]
    );

    // `cat >>` with here-string.
    let append_hs = CommandReading::of_in("cat >> log.txt <<< 'line 3'", dir.path());
    assert_eq!(append_hs.steps[0].intent, append_reading.steps[0].intent);

    // `tee` and `tee -a` (including multiple literal paths and `>/dev/null`).
    let tee_new = CommandReading::of("tee a.txt b.txt <<'EOF' >/dev/null\nhello\nEOF\n");
    assert_eq!(tee_new.steps[0].line, "Edit 2 files");
    let Intent::Edit { files } = &tee_new.steps[0].intent else {
        panic!("edit expected");
    };
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].path, "a.txt");
    assert_eq!(files[1].path, "b.txt");
    assert!(matches!(files[0].change, FileChange::Add { .. }));

    let tee_append = CommandReading::of_in("tee -a log.txt <<'EOF'\nline 3\nEOF\n", dir.path());
    assert_eq!(tee_append.steps[0].intent, append_reading.steps[0].intent);

    let tee_pipe = CommandReading::of("cat <<'EOF' | tee piped.txt\nfrom pipe\nEOF\n");
    assert_eq!(tee_pipe.steps[0].line, "Create piped.txt");
}

#[test]
fn printf_echo_and_rm_are_recognised_when_strictly_literal() {
    let p1 = CommandReading::of("printf 'alpha\\nbeta\\n' > out.txt");
    assert_eq!(p1.steps[0].line, "Create out.txt");
    let Intent::Edit { files } = &p1.steps[0].intent else {
        panic!("edit expected");
    };
    assert_eq!(
        files[0].change,
        FileChange::Add {
            lines: vec![
                DiffLine {
                    op: DiffOp::Added,
                    text: "alpha".into(),
                    old: None,
                    new: Some(1),
                },
                DiffLine {
                    op: DiffOp::Added,
                    text: "beta".into(),
                    old: None,
                    new: Some(2),
                },
            ],
        }
    );

    let p2 = CommandReading::of("printf '%s\\n' 'one' 'two' >> out.txt");
    assert_eq!(p2.steps[0].line, "Create out.txt");
    let Intent::Edit { files } = &p2.steps[0].intent else {
        panic!("edit expected");
    };
    assert_eq!(
        files[0].change,
        FileChange::Add {
            lines: vec![
                DiffLine {
                    op: DiffOp::Added,
                    text: "one".into(),
                    old: None,
                    new: Some(1),
                },
                DiffLine {
                    op: DiffOp::Added,
                    text: "two".into(),
                    old: None,
                    new: Some(2),
                },
            ],
        }
    );

    let e1 = CommandReading::of("echo 'hello world' > greeting.txt");
    assert_eq!(e1.steps[0].line, "Create greeting.txt");
    let e2 = CommandReading::of("echo -n 'plain' >> greeting.txt");
    assert_eq!(e2.steps[0].line, "Create greeting.txt");

    let r1 = CommandReading::of("rm -f stale.txt");
    assert_eq!(r1.steps[0].line, "Delete stale.txt");
    assert_eq!(
        r1.steps[0].intent,
        Intent::Edit {
            files: vec![FileEdit {
                path: "stale.txt".into(),
                change: FileChange::Delete,
            }],
        }
    );
    assert!(!r1.updates_files());

    let r2 = CommandReading::of("rm -rf a.txt b.txt");
    assert_eq!(r2.steps[0].line, "Edit 2 files");
    let Intent::Edit { files } = &r2.steps[0].intent else {
        panic!("edit expected");
    };
    assert_eq!(files.len(), 2);
    assert!(files.iter().all(|f| f.change == FileChange::Delete));
}

#[test]
fn multi_step_file_creation_with_trailing_echo_keeps_both_steps() {
    let script = "cat > /tmp/brief.md <<'EOF'\n# Brief\nStep one\nEOF\necho written\n";
    let reading = CommandReading::of(script);
    assert_eq!(reading.steps.len(), 2);
    assert_eq!(reading.steps[0].link, Link::Start);
    assert_eq!(reading.steps[0].line, "Create /tmp/brief.md");
    assert!(matches!(
        &reading.steps[0].intent,
        Intent::Edit { files } if files.len() == 1 && files[0].path == "/tmp/brief.md"
    ));
    assert_eq!(reading.steps[1].link, Link::Then);
    assert_eq!(reading.steps[1].intent, unknown("echo written"));
}

#[test]
fn dynamic_shell_writes_and_deletes_stay_unknown() {
    for script in [
        "cat > \"$OUT\" <<EOF\n$VAR\nEOF\n",
        "cat > out.txt <<EOF\n$VAR\nEOF\n",
        "cat > \"$OUT\" <<'EOF'\nhi\nEOF\n",
        "tee \"$OUT\" <<'EOF'\nhi\nEOF\n",
        "echo \"$VAR\" > out.txt",
        "echo -e 'a\\nb' > out.txt",
        "printf '%d\\n' 42 > out.txt",
        "printf -v var '%s' hi > out.txt",
        "printf '%s\\n' \"$VAR\" > out.txt",
        "rm src/*.tmp",
        "rm \"$TARGET\"",
        "rm -i file.txt",
        "cat > a.txt > b.txt <<'EOF'\nhi\nEOF\n",
    ] {
        let steps = intents(script);
        assert!(
            steps.iter().all(|i| matches!(i, Intent::Unknown { .. })),
            "{script} read as {steps:?}"
        );
    }
}

#[test]
fn cjk_file_creation_and_edit_preserve_chinese_japanese_and_korean() {
    let dir = tempfile::tempdir().expect("tempdir");
    let before = "中文标题\n日本語の行\n한국어 줄\n";
    std::fs::write(dir.path().join("i18n.txt"), before).expect("write");

    let create = "cat > fresh.txt <<'EOF'\n你好世界\nこんにちは世界\n안녕하세요 세계\nEOF\n";
    let created = CommandReading::of(create);
    let Intent::Edit { files } = &created.steps[0].intent else {
        panic!("edit expected");
    };
    let FileChange::Add { lines } = &files[0].change else {
        panic!("add expected");
    };
    let texts: Vec<&str> = lines.iter().map(|line| line.text.as_str()).collect();
    assert_eq!(texts, ["你好世界", "こんにちは世界", "안녕하세요 세계"]);

    let update = "cat > i18n.txt <<'EOF'\n中文标题\n日本語を更新\n한국어 줄\nEOF\n";
    let edited = CommandReading::of_in(update, dir.path());
    assert_eq!(edited.steps[0].line, "Edit i18n.txt");
    let Intent::Edit { files } = &edited.steps[0].intent else {
        panic!("edit expected");
    };
    let FileChange::Update { hunks, .. } = &files[0].change else {
        panic!("update expected");
    };
    assert_eq!(
        hunks[0].lines,
        vec![
            DiffLine {
                op: DiffOp::Context,
                text: "中文标题".into(),
                old: Some(1),
                new: Some(1),
            },
            DiffLine {
                op: DiffOp::Removed,
                text: "日本語の行".into(),
                old: Some(2),
                new: None,
            },
            DiffLine {
                op: DiffOp::Added,
                text: "日本語を更新".into(),
                old: None,
                new: Some(2),
            },
            DiffLine {
                op: DiffOp::Context,
                text: "한국어 줄".into(),
                old: Some(3),
                new: Some(3),
            },
        ]
    );
}

#[test]
fn whole_command_summary_absorbs_read_only_pipeline_filters() {
    let rg_head = CommandReading::of("rg xxx | head");
    let summary = rg_head.summary().expect("rg | head summary");
    assert_eq!(
        summary.intent,
        Intent::Search {
            tool: SearchTool::Rg,
            pattern: Some("xxx".into()),
            paths: vec![],
        }
    );
    assert_eq!(summary.line, "Search for \"xxx\"");

    let rg_filtered = CommandReading::of("rg -n foo src | rg -v test | sort -u | head -20 || true");
    let summary = rg_filtered.summary().expect("filtered rg summary");
    assert_eq!(
        summary.intent,
        Intent::Search {
            tool: SearchTool::Rg,
            pattern: Some("foo".into()),
            paths: vec!["src".into()],
        }
    );
    assert_eq!(summary.line, "Search for \"foo\" in src");

    let git_filtered =
        CommandReading::of("git --no-pager branch | grep -i -e meter -e 877 -e decode | head -5");
    let summary = git_filtered.summary().expect("filtered git summary");
    assert_eq!(
        summary.intent,
        Intent::Git {
            subcommand: Some("branch".into()),
        }
    );
    assert_eq!(summary.line, "Run git branch");

    let cargo_tail = CommandReading::of("cargo test -p may 2>&1 | tail -n 40");
    let summary = cargo_tail.summary().expect("cargo tail summary");
    assert_eq!(summary.line, "Run cargo test");

    let cat_head = CommandReading::of("cat src/lib.rs | head -20");
    let summary = cat_head.summary().expect("cat head summary");
    assert_eq!(
        summary.intent,
        Intent::Read {
            path: "src/lib.rs".into(),
            range: ReadRange::Head { lines: 20 },
        }
    );
    assert_eq!(summary.line, "Read the first 20 lines of src/lib.rs");

    let cat_grep = CommandReading::of("cat src/lib.rs | grep -i -e meter -e 877 | head -5");
    let summary = cat_grep.summary().expect("cat grep summary");
    assert_eq!(
        summary.intent,
        Intent::Search {
            tool: SearchTool::Grep,
            pattern: Some("meter | 877".into()),
            paths: vec!["src/lib.rs".into()],
        }
    );
    assert_eq!(summary.line, "Search for \"meter | 877\" in src/lib.rs");
}

#[test]
fn whole_command_summary_handles_leading_cd_and_rejects_compound_or_unsafe_pipelines() {
    let cd_rg = CommandReading::of("cd /repo/may && rg foo src | head -10");
    let summary = cd_rg.summary().expect("cd && rg summary");
    assert_eq!(
        summary.intent,
        Intent::Search {
            tool: SearchTool::Rg,
            pattern: Some("foo".into()),
            paths: vec!["/repo/may/src".into()],
        }
    );

    let cd_git = CommandReading::of("cd /repo/may && git log --oneline | head -5");
    assert_eq!(cd_git.summary().expect("cd && git").line, "Run git log");

    let cd_delete = CommandReading::of("cd sub && rm stale.txt");
    let cd_delete_summary = cd_delete.summary().expect("cd && rm summary");
    assert_eq!(cd_delete_summary.line, "Delete sub/stale.txt");

    // Multi-command git inspection with `cd` and `echo` banners aggregates cleanly.
    let compound = "cd /Users/lexoliu/Coding/may && echo '=== may ===' && git log -1 | head -5; git branch | grep -i -e meter -e 877 | head -5";
    let compound_summary = CommandReading::of(compound)
        .summary()
        .cloned()
        .expect("git aggregate");
    assert_eq!(compound_summary.line, "Run git log, branch");
    assert!(compound_summary.has_other_commands);

    // A pipeline with a mutating or unknown trailing stage never hides it behind stage 0.
    for unsafe_pipe in [
        "rg foo src | xargs rm",
        "rg foo src | tee out.txt",
        "rg foo src | sort -o out.txt",
        "rg foo src | head other.txt",
        "rg foo src | rg bar other_dir",
        "rg foo src | python3 -c 'print(1)'",
        "rg foo src | sh",
    ] {
        assert!(
            CommandReading::of(unsafe_pipe).summary().is_none(),
            "{unsafe_pipe} must not reduce to a whole-command summary"
        );
    }

    // Scripts with genuinely unknown commands still return None so mode 3 can
    // fall back to the fast model.
    assert!(
        CommandReading::of("my_custom_script --flag && other_unknown_tool")
            .summary()
            .is_none()
    );
}

#[test]
fn smart_heuristics_track_literal_vars_scaffolding_dominance_and_ipc_commands() {
    // Real-world script: literal var assignment + cat + heredoc write + echo banners + head reads.
    let rescue_script = r#"D=/Users/lexoliu/.may/profiles/build/sessions/anger-woman/data/issue-877-rescue
cat $D/bases.txt
cat > $D/README.md <<'EOF'
# Issue #877
notes
EOF
echo "--- patch heads ---"; head -6 $D/may-877.patch; echo ...; head -6 $D/aither-877.patch"#;

    let reading = CommandReading::of(rescue_script);
    let summary = reading
        .summary()
        .expect("rescue script extracts primary write");
    assert_eq!(
        summary.line,
        "Create /Users/lexoliu/.may/profiles/build/sessions/anger-woman/data/issue-877-rescue/README.md"
    );
    assert!(summary.has_other_commands);
    assert!(reading.edit_files().is_some());
    assert!(
        reading.pure_edit_files().is_none(),
        "auxiliary reads alongside an edit must keep raw script visible in approval prompts"
    );

    // Env-var prefixes and chained cargo checks aggregate cleanly.
    let cargo_chain = CommandReading::of(
        "cd /repo/may && cargo fmt --all && cargo clippy -p may-tui -- -D warnings && STOW_TEST_SANDBOX=off cargo nextest run -p may-tui",
    );
    assert_eq!(
        cargo_chain.summary().expect("cargo chain").line,
        "Run cargo fmt, clippy, nextest"
    );

    // May IPC commands and `gh` with read-only pipe filters.
    assert_eq!(
        CommandReading::of(r#"session search "decode meter" 2>&1 | head -30"#)
            .summary()
            .expect("session search")
            .line,
        "Run session search"
    );
    assert_eq!(
        CommandReading::of("gh pr view 1449 --json state | jq .state")
            .summary()
            .expect("gh pr view")
            .line,
        "Run gh pr view"
    );
    assert_eq!(
        CommandReading::of("issue view 1448")
            .summary()
            .expect("issue view")
            .line,
        "Run issue view"
    );

    // Multi-file reads aggregate cleanly.
    assert_eq!(
        CommandReading::of("cat a.rs; head -20 b.rs; tail -10 c.rs")
            .summary()
            .expect("multi read")
            .line,
        "Read 3 files"
    );

    // Dynamic variable assignment is never fabricated as literal.
    assert!(
        CommandReading::of("D=$(mktemp -d)\ncat > $D/out.txt <<'EOF'\nhi\nEOF")
            .summary()
            .is_none()
    );
}
