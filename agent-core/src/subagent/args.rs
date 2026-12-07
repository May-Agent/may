//! The arguments of the `subagent` command and what a call asks for.

use std::path::{Path, PathBuf};

use aither_core::llm::model::ReasoningEffort;
use aither_sandbox::SubagentGrant;
use schemars::JsonSchema;
use serde::Deserialize;

/// Reasoning effort level a `subagent --model` call may request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, JsonSchema, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    /// No reasoning.
    None,
    /// Minimal reasoning.
    Minimal,
    /// Shallow reasoning.
    Low,
    /// Balanced reasoning.
    Medium,
    /// Thorough reasoning.
    High,
    /// Extended high reasoning.
    XHigh,
    /// Maximum reasoning.
    Max,
}

impl From<Effort> for ReasoningEffort {
    fn from(effort: Effort) -> Self {
        match effort {
            Effort::None => Self::None,
            Effort::Minimal => Self::Minimal,
            Effort::Low => Self::Low,
            Effort::Medium => Self::Medium,
            Effort::High => Self::High,
            Effort::XHigh => Self::XHigh,
            Effort::Max => Self::Max,
        }
    }
}

/// Run a subagent: an autonomous agent with a context window of its own that
/// returns only its final result.
///
/// `subagent <name> "<brief>"` (or `subagent <name> - < file` / `subagent <name> - <<'EOF'`
/// to read the brief from stdin) runs the subagent `<name>` names; run
/// `subagent` alone to list the names that resolve. Its definition fixes its
/// role prompt, its model and what it may write: every subagent reads the whole
/// workspace and writes its own working directory, and one whose definition
/// allows it also writes the directories you grant with `--write` (plain
/// directories or linked git worktrees, no commits) or commits in linked git
/// worktrees with `--commit-worktrees`. Three names are reserved: `fork`
/// continues your own context, `resume` continues a finished subagent, and
/// `external` runs a connected agent.
///
/// Pass the brief inline for concise calls, or pass `-` to read long multi-line
/// briefs from stdin (`< file`, `<<'EOF'`, or a pipe).
///
/// `subagent approve --id <request>` and `subagent deny --id <request>`
/// answer a permission request one of your subagents put to you; `deny`
/// takes `--reason` for the reason the subagent reads.
#[derive(Debug, Clone, JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentArgs {
    /// The subagent to run, or `fork`, `resume`, `external`, `approve` or
    /// `deny`.
    pub name: String,
    /// Brief, or for `resume` the follow-up. Pass inline or pass `-` to read
    /// from stdin (`< file`, `<<'EOF'`, or a pipe).
    #[serde(default)]
    #[schemars(extend("x-positional" = true, "x-stdin" = "explicit"))]
    pub prompt: Option<String>,
    /// `resume` only: the id from a finished subagent's result, a single
    /// word. Ids expire with the provider's prompt cache. `approve` and
    /// `deny` take it too: the id the subagent's request reported.
    #[serde(default)]
    pub id: Option<String>,
    /// `deny` only: why the request is refused, the reason the subagent
    /// reads.
    #[serde(default)]
    pub reason: Option<String>,
    /// `external` only: the connected agent to run.
    #[serde(default)]
    pub agent: Option<String>,
    /// The `provider::model` to run this call on (`models` lists the models
    /// in play). Mutually exclusive with `tier`; refused when the definition
    /// pins `model`, and for `fork`, `resume` and `external`.
    #[serde(default)]
    pub model: Option<String>,
    /// The tier to run this call on. Mutually exclusive with `model`;
    /// refused when the definition pins `tier` or `model`, and for `fork`,
    /// `resume` and `external`.
    #[serde(default)]
    pub tier: Option<super::tier::Tier>,
    /// Reasoning effort level for this call. Allowed only with `--model`
    /// (tiers carry their own effort); supported levels vary by model
    /// (`models` lists each model's supported levels). Refused when the
    /// definition pins `effort` or `model`, and for `fork`, `resume` and
    /// `external`.
    #[serde(default)]
    pub effort: Option<Effort>,
    /// Writable directories — plain directories or linked git worktrees — the
    /// subagent may write besides its own space, when its definition allows
    /// write grants. Each must be inside what you can write. It cannot commit
    /// in these.
    #[serde(default)]
    pub write: Vec<String>,
    /// Linked git worktrees the subagent may write and commit in, when its
    /// definition allows write grants. Each must be on a branch
    /// `subagent/<id>/<name>` whose namespace `subagent/<id>/` holds no other
    /// branch. Every commit it makes is listed in its result.
    #[serde(default)]
    pub commit_worktrees: Vec<String>,
}

/// What a call asks for, checked against the reserved names.
#[derive(Debug)]
pub enum Call<'a> {
    /// Runs the subagent a name resolves to.
    Named {
        /// The name.
        name: &'a str,
        /// The directories it is granted.
        grant: Requested<'a>,
        /// The concrete model the call asks for.
        model: Option<crate::ModelSelector>,
        /// The tier the call asks for.
        tier: Option<super::tier::Tier>,
        /// The reasoning effort the call asks for (only valid with `model`).
        effort: Option<ReasoningEffort>,
    },
    /// Continues the calling agent's context.
    Fork {
        /// The directories it is granted.
        grant: Requested<'a>,
    },
    /// Runs a connected agent.
    External {
        /// The connected agent.
        agent: &'a str,
        /// The directories it is granted.
        grant: Requested<'a>,
    },
    /// Continues a finished subagent.
    Resume {
        /// Its id.
        id: &'a str,
    },
    /// Approves a subagent's pending permission request.
    Approve {
        /// The request's id.
        id: &'a str,
    },
    /// Denies a subagent's pending permission request.
    Deny {
        /// The request's id.
        id: &'a str,
        /// The reason the subagent reads.
        reason: Option<&'a str>,
    },
}

/// The directories a call asks to grant, as written.
#[derive(Debug, Clone, Copy)]
pub struct Requested<'a> {
    write: &'a [String],
    commit_worktrees: &'a [String],
}

impl Requested<'_> {
    /// Whether nothing is granted.
    pub const fn is_empty(&self) -> bool {
        self.write.is_empty() && self.commit_worktrees.is_empty()
    }

    /// The writable and the committing directories, relative paths resolved
    /// against `working_dir`.
    fn paths(&self, working_dir: Option<&Path>) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let resolve = |path: &String| {
            let path = Path::new(path);
            match working_dir {
                Some(base) if path.is_relative() => base.join(path),
                _ => path.to_path_buf(),
            }
        };
        (
            self.write.iter().map(resolve).collect(),
            self.commit_worktrees.iter().map(resolve).collect(),
        )
    }

    /// The grant beyond the subagent's own space.
    pub fn grant(&self, working_dir: Option<&Path>) -> SubagentGrant {
        let (write, commit_worktrees) = self.paths(working_dir);
        let grant = write
            .into_iter()
            .fold(SubagentGrant::new(), SubagentGrant::with_worktree);
        commit_worktrees
            .into_iter()
            .fold(grant, SubagentGrant::with_committing_worktree)
    }

    /// The granted directories, resolved as [`grant`](Self::grant) resolves
    /// them: the plain writable directories, then the committing worktrees.
    pub fn granted(&self, working_dir: Option<&Path>) -> Vec<PathBuf> {
        let (write, commit_worktrees) = self.paths(working_dir);
        write.into_iter().chain(commit_worktrees).collect()
    }
}

impl SubagentArgs {
    /// The subagent a call runs, by the name its result reports; `None` for
    /// `resume`.
    #[must_use]
    pub fn subagent(&self) -> Option<&str> {
        match self.name.as_str() {
            "resume" => None,
            "external" => self.agent.as_deref(),
            name => Some(name),
        }
    }

    /// What the call asks for, refusing an option its name does not take.
    ///
    /// # Errors
    /// Returns the refusal the model reads.
    pub fn call(&self) -> anyhow::Result<Call<'_>> {
        let grant = Requested {
            write: &self.write,
            commit_worktrees: &self.commit_worktrees,
        };
        let name = self.name.as_str();
        if !matches!(name, "resume" | "approve" | "deny") && self.id.is_some() {
            anyhow::bail!(
                "`--id` names a subagent run or request: use it with `subagent resume`, `approve`, or `deny`"
            );
        }
        if name != "external" && self.agent.is_some() {
            anyhow::bail!("`--agent` names a connected agent: use it with `subagent external`");
        }
        if self.model.is_some() && self.tier.is_some() {
            anyhow::bail!("a `subagent` call takes `--model` or `--tier`, not both");
        }
        let model = self
            .model
            .as_deref()
            .map(str::parse::<crate::ModelSelector>)
            .transpose()
            .map_err(|error| {
                anyhow::anyhow!("{error}; run `models` to see the models a call may run on")
            })?;
        let choosing = model.is_some() || self.tier.is_some() || self.effort.is_some();
        if matches!(name, "approve" | "deny") {
            if choosing {
                anyhow::bail!("`subagent {name}` takes no `--model`, `--tier` or `--effort`");
            }
            if !grant.is_empty() || self.agent.is_some() {
                anyhow::bail!("`subagent {name}` answers a request: it takes only `--id`");
            }
            if self.prompt.is_some() {
                anyhow::bail!("`subagent {name}` takes no prompt");
            }
            let Some(id) = self.id.as_deref() else {
                anyhow::bail!(
                    "`subagent {name}` takes the `--id` of the subagent's request to answer"
                );
            };
            if name == "approve" && self.reason.is_some() {
                anyhow::bail!("only `subagent deny` takes a `--reason`");
            }
            return Ok(match name {
                "approve" => Call::Approve { id },
                _ => Call::Deny {
                    id,
                    reason: self.reason.as_deref(),
                },
            });
        }
        if self.reason.is_some() {
            anyhow::bail!("only `subagent deny` takes a `--reason`");
        }
        if self.prompt.is_none() {
            anyhow::bail!(
                "missing brief: pass \"<brief>\" inline or `-` to read from stdin (e.g. `subagent {name} - < file` or `subagent {name} - <<'EOF'`)"
            );
        }
        Ok(match name {
            "resume" => {
                let Some(id) = self.id.as_deref() else {
                    anyhow::bail!(
                        "`subagent resume` takes the `--id` of the finished subagent to continue"
                    );
                };
                if !grant.is_empty() {
                    anyhow::bail!(
                        "a continued subagent keeps what it was granted: `subagent resume` takes no `--write` or `--commit-worktrees`"
                    );
                }
                if choosing {
                    anyhow::bail!(
                        "a continued subagent keeps the model it ran on: `subagent resume` takes no `--model`, `--tier` or `--effort`"
                    );
                }
                Call::Resume { id }
            }
            "fork" => {
                if choosing {
                    anyhow::bail!(
                        "a fork continues your context on your model: `subagent fork` takes no `--model`, `--tier` or `--effort`"
                    );
                }
                Call::Fork { grant }
            }
            "external" => {
                let Some(agent) = self.agent.as_deref() else {
                    anyhow::bail!("`subagent external` takes the `--agent` to run");
                };
                if choosing {
                    anyhow::bail!(
                        "a connected agent runs on its own model: `subagent external` takes no `--model`, `--tier` or `--effort`"
                    );
                }
                Call::External { agent, grant }
            }
            name => {
                if self.effort.is_some() && model.is_none() {
                    anyhow::bail!(
                        "`--effort` requires `--model` (a tier already carries its own effort; run `models` to see models and their supported effort levels)"
                    );
                }
                Call::Named {
                    name,
                    grant,
                    model,
                    tier: self.tier,
                    effort: self.effort.map(Into::into),
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(name: &str) -> SubagentArgs {
        serde_json::from_value(serde_json::json!({"name": name, "prompt": "do the task"}))
            .expect("arguments parse")
    }

    #[test]
    fn reserved_names_take_their_own_options() {
        assert!(matches!(args("fork").call(), Ok(Call::Fork { .. })));
        assert!(args("resume").call().is_err());
        assert!(args("external").call().is_err());
        let mut named = args("explore");
        named.id = Some("amber".into());
        assert!(named.call().is_err());
        named.id = None;
        named.agent = Some("devin".into());
        assert!(named.call().is_err());
    }

    #[test]
    fn a_resume_takes_no_grant() {
        let mut resume = args("resume");
        resume.id = Some("amber".into());
        assert!(matches!(resume.call(), Ok(Call::Resume { id: "amber" })));
        resume.write.push("w".into());
        let error = resume.call().unwrap_err().to_string();
        assert!(error.contains("`--write`"), "{error}");
    }

    #[test]
    fn write_flag_parses_and_unknown_worktrees_flag_is_rejected() {
        let schema = serde_json::to_value(schemars::schema_for!(SubagentArgs)).expect("schema");

        let parsed: SubagentArgs = serde_json::from_value(
            crate::ipc::cli_to_json(
                &schema,
                &[
                    "general".into(),
                    "edit files".into(),
                    "--write".into(),
                    "dir-a".into(),
                    "--write".into(),
                    "dir-b".into(),
                ],
            )
            .expect("--write parses"),
        )
        .expect("SubagentArgs deserializes");
        assert_eq!(parsed.write, ["dir-a", "dir-b"]);
        assert!(matches!(
            parsed.call(),
            Ok(Call::Named {
                name: "general",
                ..
            })
        ));

        let cli_err = crate::ipc::cli_to_json(
            &schema,
            &[
                "general".into(),
                "edit files".into(),
                "--worktrees".into(),
                "dir-a".into(),
            ],
        )
        .expect_err("unknown --worktrees flag must be rejected");
        assert!(
            cli_err.to_string().contains("worktrees"),
            "rejection should name the unknown flag: {cli_err}"
        );

        let json_err = serde_json::from_value::<SubagentArgs>(serde_json::json!({
            "name": "general",
            "prompt": "edit files",
            "worktrees": ["dir-a"]
        }))
        .expect_err("unknown JSON field `worktrees` must be rejected");
        assert!(
            json_err.to_string().contains("worktrees"),
            "rejection should name the unknown field: {json_err}"
        );
    }

    #[test]
    fn model_and_tier_are_mutually_exclusive_and_named_only() {
        let mut named = args("general");
        named.model = Some("openai::gpt-5".into());
        assert!(matches!(
            named.call(),
            Ok(Call::Named { model: Some(_), .. })
        ));
        named.tier = Some(crate::subagent::Tier::Fast);
        assert!(named.call().is_err(), "--model and --tier exclude");
        named.model = None;
        assert!(matches!(
            named.call(),
            Ok(Call::Named {
                tier: Some(crate::subagent::Tier::Fast),
                ..
            })
        ));

        for reserved in ["fork", "external", "resume"] {
            let mut call = args(reserved);
            call.agent = (reserved == "external").then(|| "devin".to_string());
            call.id = (reserved == "resume").then(|| "amber".to_string());
            call.model = Some("openai::gpt-5".into());
            assert!(call.call().is_err(), "{reserved} refuses --model");
            call.model = None;
            call.tier = Some(crate::subagent::Tier::Fast);
            assert!(call.call().is_err(), "{reserved} refuses --tier");
        }

        let mut bad = args("general");
        bad.model = Some("gpt-5".into());
        let error = bad.call().unwrap_err().to_string();
        assert!(error.contains("`models`"), "{error}");
    }

    #[test]
    fn prompt_is_required_and_prompt_file_is_rejected() {
        let inline: SubagentArgs =
            serde_json::from_value(serde_json::json!({"name": "explore", "prompt": "trace foo"}))
                .expect("inline prompt parses");
        assert!(matches!(
            inline.call(),
            Ok(Call::Named {
                name: "explore",
                ..
            })
        ));

        let err = serde_json::from_value::<SubagentArgs>(serde_json::json!({
            "name": "explore",
            "prompt_file": "brief.md"
        }))
        .expect_err("prompt_file field must be rejected");
        assert!(err.to_string().contains("prompt_file"), "{err}");

        let neither: SubagentArgs =
            serde_json::from_value(serde_json::json!({"name": "explore"})).expect("neither parses");
        let missing_err = neither.call().expect_err("missing brief is refused");
        assert!(missing_err.to_string().contains("stdin"), "{missing_err}");
    }

    #[test]
    fn effort_requires_explicit_model_and_is_refused_on_tiers_and_reserved() {
        let mut with_model = args("general");
        with_model.model = Some("openai::gpt-5".into());
        with_model.effort = Some(Effort::Low);
        assert!(matches!(
            with_model.call(),
            Ok(Call::Named {
                model: Some(_),
                effort: Some(ReasoningEffort::Low),
                ..
            })
        ));

        let mut without_model = args("general");
        without_model.effort = Some(Effort::Low);
        let err = without_model
            .call()
            .expect_err("--effort without --model must fail")
            .to_string();
        assert!(err.contains("--model"), "{err}");

        let mut with_tier = args("general");
        with_tier.tier = Some(crate::subagent::Tier::Fast);
        with_tier.effort = Some(Effort::Low);
        let err = with_tier
            .call()
            .expect_err("--effort with --tier must fail")
            .to_string();
        assert!(err.contains("--model"), "{err}");

        for reserved in ["fork", "external", "resume", "approve", "deny"] {
            let mut call = args(reserved);
            call.agent = (reserved == "external").then(|| "devin".to_string());
            call.id =
                matches!(reserved, "resume" | "approve" | "deny").then(|| "amber".to_string());
            if matches!(reserved, "approve" | "deny") {
                call.prompt = None;
            }
            call.effort = Some(Effort::Low);
            assert!(call.call().is_err(), "{reserved} refuses --effort");
        }
    }

    #[test]
    fn approve_and_deny_parse_from_cli_and_validate() {
        let schema = serde_json::to_value(schemars::schema_for!(SubagentArgs)).expect("schema");
        let parse = |argv: &[&str]| -> SubagentArgs {
            let words: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
            let value = crate::ipc::cli_to_json(&schema, &words).expect("cli parses");
            serde_json::from_value(value).expect("deserializes")
        };

        let approve = parse(&["approve", "--id", "req-42"]);
        assert!(matches!(
            approve.call().expect("approve valid"),
            Call::Approve { id: "req-42" }
        ));

        let deny = parse(&["deny", "--id", "req-42", "--reason", "outside scope"]);
        assert!(matches!(
            deny.call().expect("deny valid"),
            Call::Deny {
                id: "req-42",
                reason: Some("outside scope")
            }
        ));

        let invalid = parse(&["explore", "check", "--id", "req-42"]);
        assert!(invalid.call().is_err());
    }
}
