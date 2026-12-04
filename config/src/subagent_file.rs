//! Subagent definitions.
//!
//! A subagent is a TOML file named after the subagent it defines:
//!
//! ```toml
//! name = "explore"
//! description = "Investigates a codebase and returns its conclusion."
//! tier = "fast"            # advanced, balanced or fast; absent: the fast model routes the brief
//! model = "openai::gpt-5"  # or pin a concrete `provider::model`; `tier` and `model` are mutually exclusive
//! access = "read_only"     # or "worktrees": writes the worktrees its caller grants
//! prompt = '''
//! You investigate the workspace for the task in the brief.
//! '''
//! ```
//!
//! aither bundles none: the embedder supplies its definitions to the
//! `SubagentTool`, and `subagent <name>` looks a name up among them first,
//! then as `<name>.toml` in `agents/` under the calling terminal's working
//! directory; an embedder's definition shadows a local one of the same name.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_fs as fs;
use futures_lite::stream::StreamExt;
use serde::Deserialize;

use aither_models::ModelTier;

/// The names `subagent` gives its own forms; no definition can take one.
pub const RESERVED_SUBAGENT_NAMES: [&str; 3] = ["fork", "resume", "external"];

/// The directory under a working directory that holds its subagents.
pub const LOCAL_SUBAGENTS_DIR: &str = "agents";

// The subagent definitions May ships, one TOML file each.
static SUBAGENTS_DIR: include_dir::Dir<'_> =
    include_dir::include_dir!("$CARGO_MANIFEST_DIR/../subagents");

/// The subagents May ships: the definitions `subagent <name>` runs.
///
/// # Panics
///
/// Panics when an embedded definition is invalid, which a test rules out.
#[must_use]
pub fn bundled_definitions() -> Vec<SubagentDefinition> {
    SUBAGENTS_DIR
        .files()
        .map(|file| {
            let path = file.path().display();
            let source = file
                .contents_utf8()
                .unwrap_or_else(|| panic!("subagent definition {path} is not UTF-8"));
            SubagentDefinition::parse(source)
                .unwrap_or_else(|error| panic!("subagent definition {path}: {error}"))
        })
        .collect()
}

/// What a subagent may write besides its own working directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentAccess {
    /// Nothing: it reads the workspace and writes only its own space, and
    /// its scripts cannot run outside the sandbox.
    ReadOnly,
    /// The worktrees its caller grants, within the caller's own authority.
    Worktrees,
}

/// A subagent definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentDefinition {
    /// The name `subagent <name>` runs it by, which its file is named after.
    pub name: String,
    /// When to use it, as the delegating model reads it.
    pub description: String,
    /// Its role prompt; the caller's brief is its first message.
    pub prompt: String,
    /// The model tier it runs on; `None` lets the fast model route each
    /// brief to a tier. Mutually exclusive with [`model`](Self::model).
    pub tier: Option<ModelTier>,
    /// The concrete `provider::model` it runs on, pinned past any tier and
    /// past what a call may choose; `None` leaves the choice to `tier`.
    pub model: Option<may_protocol::model_selector::ModelSelector>,
    /// The reasoning effort pinned by the definition; when set, callers cannot
    /// override it with `--effort`.
    pub effort: Option<aither_core::llm::model::ReasoningEffort>,
    /// What it may write besides its own working directory.
    pub access: SubagentAccess,
}

/// The fields of a definition file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DefinitionFile {
    name: String,
    description: String,
    prompt: String,
    #[serde(default)]
    tier: Option<ModelTier>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<aither_core::llm::model::ReasoningEffort>,
    access: SubagentAccess,
}

/// Why a definition is invalid.
#[derive(Debug, thiserror::Error)]
pub enum DefinitionError {
    /// The file is not a definition in TOML.
    #[error("{0}")]
    Toml(#[from] toml::de::Error),
    /// A text field is blank.
    #[error("`{0}` must not be empty")]
    Empty(&'static str),
    /// The name is one `subagent` gives its own forms.
    #[error("the name '{0}' is reserved for `subagent {0}`")]
    Reserved(String),
    /// The name cannot be a file name.
    #[error("the name '{0}' may hold only ASCII letters, digits, `-` and `_`")]
    InvalidName(String),
    /// The model selector is invalid.
    #[error(transparent)]
    Model(#[from] may_protocol::model_selector::ModelSelectorParseError),
    /// `tier` and `model` were both declared.
    #[error("a definition takes `tier` or `model`, not both")]
    TierAndModel,
    /// `effort` is not supported by the pinned `model`.
    #[error(transparent)]
    Effort(#[from] crate::effort::ModelEffortError),
}

/// Checks that `name` can name a subagent: a file name of ASCII letters,
/// digits, `-` and `_` that `subagent` does not reserve.
///
/// # Errors
///
/// Returns why `name` cannot name a subagent.
pub fn validate_subagent_name(name: &str) -> Result<(), DefinitionError> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(DefinitionError::InvalidName(name.to_string()));
    }
    if RESERVED_SUBAGENT_NAMES.contains(&name) {
        return Err(DefinitionError::Reserved(name.to_string()));
    }
    Ok(())
}

impl SubagentDefinition {
    /// Parses a definition from its TOML source.
    ///
    /// # Errors
    ///
    /// Returns an error when the source is not a definition, a field is
    /// blank, or the name cannot name a subagent.
    pub fn parse(source: &str) -> Result<Self, DefinitionError> {
        let file: DefinitionFile = toml::from_str(source)?;
        validate_subagent_name(&file.name)?;
        for (field, value) in [("description", &file.description), ("prompt", &file.prompt)] {
            if value.trim().is_empty() {
                return Err(DefinitionError::Empty(field));
            }
        }
        // A bad selector reports itself before the `tier`/`model` overlap
        // does — the name is the more specific diagnosis.
        let model = file
            .model
            .map(|model| model.parse())
            .transpose()
            .map_err(DefinitionError::Model)?;
        if file.tier.is_some() && model.is_some() {
            return Err(DefinitionError::TierAndModel);
        }
        if let (Some(selector), Some(effort)) = (model.as_ref(), file.effort) {
            crate::effort::validate_model_effort(
                selector,
                Some(crate::config::ProviderType::from_id(selector.provider_id())),
                effort,
            )?;
        }
        Ok(Self {
            name: file.name,
            description: file.description.trim().to_string(),
            prompt: file.prompt.trim().to_string(),
            tier: file.tier,
            model,
            effort: file.effort,
            access: file.access,
        })
    }
}

fn definition_path(dir: &Path, name: &str) -> PathBuf {
    let mut file_name = String::with_capacity(name.len() + 5);
    file_name.push_str(name);
    file_name.push_str(".toml");
    dir.join(file_name)
}

/// Why `subagent <name>` resolved no definition.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    /// The name cannot name a subagent.
    #[error(transparent)]
    Name(#[from] DefinitionError),
    /// Neither the embedder's definitions nor the working directory hold the name.
    #[error(
        "no subagent '{name}': the embedder defines none of that name and {} holds no {name}.toml",
        local.display()
    )]
    NotFound {
        /// The name looked up.
        name: String,
        /// The working directory's `agents/`.
        local: PathBuf,
    },
    /// A definition file cannot be read.
    #[error("cannot read the subagent definition {}: {error}", path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// What failed.
        error: std::io::Error,
    },
    /// A definition file is invalid.
    #[error("the subagent definition {} is invalid: {error}", path.display())]
    Invalid {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        error: DefinitionError,
    },
    /// A definition file names another subagent than its file name does.
    #[error("the subagent definition {} names '{declared}'; its file is named after the subagent it defines", path.display())]
    Misnamed {
        /// The file.
        path: PathBuf,
        /// The name the file declares.
        declared: String,
    },
}

/// The two places a subagent name resolves in.
#[derive(Debug, Clone, Copy)]
pub struct SubagentLookup<'a> {
    /// The definitions the embedder supplied, by name.
    pub definitions: &'a BTreeMap<String, SubagentDefinition>,
    /// The working directory whose `agents/` is looked in second.
    pub working_dir: &'a Path,
}

/// A subagent a name resolves to, as the listing of resolvable names shows
/// it: its description, or why its definition is invalid.
#[derive(Debug)]
pub struct Listed {
    /// The subagent's name.
    pub name: String,
    /// Its description, or why its definition is invalid.
    pub description: Result<String, String>,
}

impl SubagentLookup<'_> {
    fn local(&self) -> PathBuf {
        self.working_dir.join(LOCAL_SUBAGENTS_DIR)
    }

    /// The definition `name` resolves to: the embedder's, else the working
    /// directory's.
    ///
    /// # Errors
    /// Fails when the name is invalid or no definition resolves.
    pub async fn resolve(&self, name: &str) -> Result<SubagentDefinition, ResolveError> {
        validate_subagent_name(name)?;
        if let Some(definition) = self.definitions.get(name) {
            return Ok(definition.clone());
        }
        if let Some(definition) = load(&definition_path(&self.local(), name), name).await? {
            return Ok(definition);
        }
        Err(ResolveError::NotFound {
            name: name.to_string(),
            local: self.local(),
        })
    }

    /// Every name that resolves, by name, with what each resolves to.
    pub async fn resolvable(&self) -> Vec<Listed> {
        let local_dir = self.local();
        let local = names_in(&local_dir).await;
        let unshadowed: Vec<String> = local
            .into_iter()
            .filter(|name| !self.definitions.contains_key(name))
            .collect();
        let mut names: Vec<String> = self.definitions.keys().cloned().collect();
        names.extend(unshadowed);
        names.sort();
        futures::future::join_all(names.into_iter().map(|name| async move {
            let description = self
                .resolve(&name)
                .await
                .map(|definition| definition.description)
                .map_err(|error| error.to_string());
            Listed { name, description }
        }))
        .await
    }
}

/// Loads the definition at `path`, which `name` was looked up as; `None`
/// when there is no such file.
async fn load(path: &Path, name: &str) -> Result<Option<SubagentDefinition>, ResolveError> {
    let source = match fs::read_to_string(path).await {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ResolveError::Read {
                path: path.to_path_buf(),
                error,
            });
        }
    };
    let definition = SubagentDefinition::parse(&source).map_err(|error| ResolveError::Invalid {
        path: path.to_path_buf(),
        error,
    })?;
    if definition.name != name {
        return Err(ResolveError::Misnamed {
            path: path.to_path_buf(),
            declared: definition.name,
        });
    }
    Ok(Some(definition))
}

/// The subagent names `dir` holds definitions for; none when it does not
/// exist or cannot be read.
async fn names_in(dir: &Path) -> Vec<String> {
    let Ok(mut entries) = fs::read_dir(dir).await else {
        return Vec::new();
    };
    let mut names = Vec::new();
    while let Some(Ok(entry)) = entries.next().await {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "toml")
            && let Some(name) = path.file_stem().and_then(|stem| stem.to_str())
            && validate_subagent_name(name).is_ok()
        {
            names.push(name.to_string());
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFINITION: &str = r#"
name = "reviewer"
description = "Reviews a change."
tier = "balanced"
access = "worktrees"
prompt = '''
You review.
'''
"#;

    #[test]
    fn a_definition_parses_with_its_tier_and_access() {
        let definition = SubagentDefinition::parse(DEFINITION).unwrap();
        assert_eq!(
            definition,
            SubagentDefinition {
                name: "reviewer".to_string(),
                description: "Reviews a change.".to_string(),
                prompt: "You review.".to_string(),
                tier: Some(ModelTier::Balanced),
                model: None,
                effort: None,
                access: SubagentAccess::Worktrees,
            }
        );
        let pinned_effort =
            SubagentDefinition::parse(&format!("{DEFINITION}effort = \"low\"\n")).unwrap();
        assert_eq!(
            pinned_effort.effort,
            Some(aither_core::llm::model::ReasoningEffort::Low)
        );
        let routed =
            SubagentDefinition::parse(&DEFINITION.replace("tier = \"balanced\"\n", "")).unwrap();
        assert_eq!(routed.tier, None);
        assert_eq!(routed.model, None);
        assert_eq!(routed.effort, None);
    }

    #[test]
    fn an_invalid_definition_is_refused_with_why() {
        let cases = [
            (DEFINITION.replace("access = \"worktrees\"\n", ""), "access"),
            (
                DEFINITION.replace("tier = \"balanced\"", "tier = \"huge\""),
                "huge",
            ),
            (
                format!("{DEFINITION}model = \"fast\"\n"),
                "invalid model selector 'fast'",
            ),
            (
                DEFINITION.replace(
                    "tier = \"balanced\"",
                    "tier = \"balanced\"\nmodel = \"openai::gpt-5\"",
                ),
                "takes `tier` or `model`, not both",
            ),
            (
                DEFINITION.replace("Reviews a change.", "  "),
                "`description` must not be empty",
            ),
            (
                DEFINITION.replace("\"reviewer\"", "\"fork\""),
                "reserved for `subagent fork`",
            ),
            (
                DEFINITION.replace("\"reviewer\"", "\"../up\""),
                "may hold only ASCII letters",
            ),
        ];
        for (source, expected) in cases {
            let error = SubagentDefinition::parse(&source).expect_err(&source);
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    fn definitions<'a>(
        named: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> BTreeMap<String, SubagentDefinition> {
        named
            .into_iter()
            .map(|(name, description)| {
                let definition = SubagentDefinition::parse(
                    &DEFINITION
                        .replace("\"reviewer\"", &format!("\"{name}\""))
                        .replace("Reviews a change.", description),
                )
                .unwrap();
                (name.to_string(), definition)
            })
            .collect()
    }

    fn write(dir: &Path, name: &str, description: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            definition_path(dir, name),
            DEFINITION
                .replace("\"reviewer\"", &format!("\"{name}\""))
                .replace("Reviews a change.", description),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn an_embedder_name_shadows_the_working_directorys_and_the_lookup_says_where_it_looked() {
        let work = tempfile::tempdir().unwrap();
        let local = work.path().join(LOCAL_SUBAGENTS_DIR);
        let definitions =
            definitions([("shared", "the embedder one"), ("only-embedder", "defined")]);
        write(&local, "shared", "the local one");
        write(&local, "only-local", "the local one");
        let lookup = SubagentLookup {
            definitions: &definitions,
            working_dir: work.path(),
        };

        assert_eq!(
            lookup.resolve("shared").await.unwrap().description,
            "the embedder one"
        );
        assert_eq!(
            lookup.resolve("only-local").await.unwrap().description,
            "the local one"
        );
        let missing = lookup.resolve("missing").await.unwrap_err().to_string();
        assert_eq!(
            missing,
            format!(
                "no subagent 'missing': the embedder defines none of that name and {} holds no missing.toml",
                local.display()
            )
        );
        assert!(matches!(
            lookup.resolve("../shared").await,
            Err(ResolveError::Name(DefinitionError::InvalidName(_)))
        ));

        let listed: Vec<(String, String)> = lookup
            .resolvable()
            .await
            .into_iter()
            .map(|listed| (listed.name, listed.description.unwrap()))
            .collect();
        assert_eq!(
            listed,
            [
                ("only-embedder".to_string(), "defined".to_string()),
                ("only-local".to_string(), "the local one".to_string()),
                ("shared".to_string(), "the embedder one".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn a_definition_file_named_unlike_its_file_is_refused() {
        let work = tempfile::tempdir().unwrap();
        let local = work.path().join(LOCAL_SUBAGENTS_DIR);
        write(&local, "inner", "described");
        std::fs::rename(
            definition_path(&local, "inner"),
            definition_path(&local, "outer"),
        )
        .unwrap();
        let none = BTreeMap::new();
        let lookup = SubagentLookup {
            definitions: &none,
            working_dir: work.path(),
        };
        let error = lookup.resolve("outer").await.unwrap_err();
        assert!(
            matches!(error, ResolveError::Misnamed { ref declared, .. } if declared == "inner")
        );
    }

    #[tokio::test]
    async fn no_definitions_resolve_and_list_nothing() {
        let work = tempfile::tempdir().unwrap();
        let none = BTreeMap::new();
        let lookup = SubagentLookup {
            definitions: &none,
            working_dir: work.path(),
        };
        assert!(lookup.resolvable().await.is_empty());
        for bundled_name in ["explore", "research", "audit", "review", "plan", "general"] {
            assert!(matches!(
                lookup.resolve(bundled_name).await,
                Err(ResolveError::NotFound { .. })
            ));
        }
    }

    #[test]
    fn bundled_explore_pins_fast_tier_and_low_effort() {
        let defs = bundled_definitions();
        let explore = defs
            .into_iter()
            .find(|def| def.name == "explore")
            .expect("bundled explore definition");
        assert_eq!(explore.tier, Some(ModelTier::Fast));
        assert_eq!(
            explore.effort,
            Some(aither_core::llm::model::ReasoningEffort::Low)
        );
        assert_eq!(explore.access, SubagentAccess::ReadOnly);
    }

    #[test]
    fn model_pinned_definition_validates_effort_for_that_model() {
        let valid = DEFINITION.replace(
            "tier = \"balanced\"",
            "model = \"google::gemini-2.5-pro\"\neffort = \"high\"",
        );
        let def = SubagentDefinition::parse(&valid).expect("valid google effort");
        assert_eq!(
            def.effort,
            Some(aither_core::llm::model::ReasoningEffort::High)
        );

        let invalid = DEFINITION.replace(
            "tier = \"balanced\"",
            "model = \"google::gemini-2.5-pro\"\neffort = \"max\"",
        );
        let err = SubagentDefinition::parse(&invalid).expect_err("google rejects max");
        assert!(
            err.to_string().contains("minimal, low, medium, high"),
            "{err}"
        );
    }
}
