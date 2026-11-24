//! What an AI CLI is doing, told from what it draws: rules over its screen and its terminal
//! title, without asking a model.
//!
//! The rule files (`manifests/*.toml`), their format and how they match are herdr's
//! (<https://github.com/herdrdev/herdr> at e8d7d970, Apache-2.0: `LICENSE-herdr`), unchanged
//! but for the code, which was rewritten from its `src/detect/manifest.rs`. Claude Code's and
//! Codex's are bundled. A file of that format in the app's `agent-detection` directory adds
//! an agent or replaces a bundled one ([`ScreenRules::load`]); one without rules turns an
//! agent's off.
//!
//! A rule names the [`Region`] it looks at, gates over that text and a state. Of the rules
//! that match, the one of the highest priority decides (the first of equals).

mod regions;

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regex::Regex;
use serde::Deserialize;

use regions::Region;

/// The newest rule file format understood (herdr's `min_engine_version`).
const ENGINE_VERSION: u32 = 3;

const BUNDLED: [&str; 2] = [include_str!("manifests/claude.toml"), include_str!("manifests/codex.toml")];

/// What rules look at: the live screen (not what the user scrolled to) and the title.
#[derive(Debug, Clone, Copy)]
pub struct Screen<'a> {
    pub text: &'a str,
    pub title: &'a str,
}

/// What the rules say of a screen, with the rule that decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Working { rule: String },
    /// Asking for an approval or an answer.
    Blocked { rule: String },
    /// Ready for a prompt.
    Idle { rule: String },
    /// A view over the program (a transcript, a menu) that hides what it is doing.
    Covered { rule: String },
    NoMatch,
}

#[derive(Debug, thiserror::Error)]
pub enum RulesError {
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("{path}: {source}")]
    Invalid { path: PathBuf, source: InvalidRules },
}

#[derive(Debug, thiserror::Error)]
pub enum InvalidRules {
    #[error("not a rule file: {0}")]
    Format(#[from] toml::de::Error),
    #[error("needs engine version {0}, this is {ENGINE_VERSION}")]
    Engine(u32),
    #[error("rule {rule}: unknown region {region:?}")]
    Region { rule: String, region: String },
    #[error("rule {rule}: {source}")]
    Regex { rule: String, source: regex::Error },
    #[error("rule {0} matches every screen")]
    MatchesAll(String),
}

// --- the file --------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    id: String,
    #[serde(default, rename = "version")]
    _version: Option<String>,
    #[serde(default)]
    min_engine_version: u32,
    #[serde(default, rename = "updated_at")]
    _updated_at: Option<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    rules: Vec<RuleFile>,
}

// `flatten` (the gate) and `deny_unknown_fields` cannot be combined: the gate's fields are
// repeated.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleFile {
    id: String,
    state: RuleState,
    #[serde(default)]
    priority: i32,
    #[serde(default = "whole_recent")]
    region: String,
    // herdr's evidence flags: what tells its published states apart, not which rule matches.
    #[serde(default, rename = "visible_idle")]
    _visible_idle: bool,
    #[serde(default, rename = "visible_blocker")]
    _visible_blocker: bool,
    #[serde(default, rename = "visible_working")]
    _visible_working: bool,
    #[serde(default)]
    skip_state_update: bool,
    #[serde(default)]
    all: Vec<GateFile>,
    #[serde(default)]
    any: Vec<GateFile>,
    #[serde(default)]
    not: Vec<GateFile>,
    #[serde(default)]
    contains: Vec<String>,
    #[serde(default)]
    regex: Vec<String>,
    #[serde(default)]
    line_regex: Vec<String>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum RuleState {
    Idle,
    Working,
    Blocked,
    Unknown,
}

fn whole_recent() -> String {
    "whole_recent".to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GateFile {
    #[serde(default)]
    all: Vec<GateFile>,
    #[serde(default)]
    any: Vec<GateFile>,
    #[serde(default)]
    not: Vec<GateFile>,
    #[serde(default)]
    contains: Vec<String>,
    #[serde(default)]
    regex: Vec<String>,
    #[serde(default)]
    line_regex: Vec<String>,
}

// --- the rules -------------------------------------------------------------------------------

/// Matches when every one of its conditions does.
#[derive(Debug)]
struct Gate {
    all: Vec<Gate>,
    /// Any one of these; none given is no condition.
    any: Vec<Gate>,
    /// None of these.
    not: Vec<Gate>,
    /// Lowercase: matched whatever the case.
    contains: Vec<String>,
    regex: Vec<Regex>,
    /// Each matches some line.
    line_regex: Vec<Regex>,
}

impl Gate {
    fn compile(file: GateFile) -> Result<Self, regex::Error> {
        let gates = |files: Vec<GateFile>| files.into_iter().map(Gate::compile).collect::<Result<Vec<_>, _>>();
        let patterns = |patterns: Vec<String>| patterns.iter().map(|p| Regex::new(p)).collect::<Result<Vec<_>, _>>();
        Ok(Self {
            all: gates(file.all)?,
            any: gates(file.any)?,
            not: gates(file.not)?,
            contains: file.contains.iter().map(|text| text.to_lowercase()).collect(),
            regex: patterns(file.regex)?,
            line_regex: patterns(file.line_regex)?,
        })
    }

    /// Nothing it requires to be there.
    fn is_unconditional(&self) -> bool {
        self.all.is_empty()
            && self.any.is_empty()
            && self.contains.is_empty()
            && self.regex.is_empty()
            && self.line_regex.is_empty()
    }

    fn matches(&self, text: &str, lowercase: &str) -> bool {
        self.contains.iter().all(|needle| lowercase.contains(needle))
            && self.regex.iter().all(|regex| regex.is_match(text))
            && self.line_regex.iter().all(|regex| text.lines().any(|line| regex.is_match(line)))
            && self.all.iter().all(|gate| gate.matches(text, lowercase))
            && (self.any.is_empty() || self.any.iter().any(|gate| gate.matches(text, lowercase)))
            && !self.not.iter().any(|gate| gate.matches(text, lowercase))
    }
}

#[derive(Debug)]
struct Rule {
    verdict: Verdict,
    priority: i32,
    region: Region,
    gate: Gate,
}

impl Rule {
    fn compile(file: RuleFile) -> Result<Self, InvalidRules> {
        let rule = file.id;
        let Some(region) = Region::parse(&file.region) else {
            return Err(InvalidRules::Region { rule, region: file.region });
        };
        let gate = Gate::compile(GateFile {
            all: file.all,
            any: file.any,
            not: file.not,
            contains: file.contains,
            regex: file.regex,
            line_regex: file.line_regex,
        })
        .map_err(|source| InvalidRules::Regex { rule: rule.clone(), source })?;
        if gate.is_unconditional() {
            return Err(InvalidRules::MatchesAll(rule));
        }
        let verdict = match (file.skip_state_update, file.state) {
            (true, _) => Verdict::Covered { rule },
            (false, RuleState::Working) => Verdict::Working { rule },
            (false, RuleState::Blocked) => Verdict::Blocked { rule },
            (false, RuleState::Idle) => Verdict::Idle { rule },
            (false, RuleState::Unknown) => Verdict::NoMatch,
        };
        Ok(Self { verdict, priority: file.priority, region, gate })
    }

    fn matches(&self, screen: Screen<'_>) -> bool {
        let text = self.region.text(screen);
        self.gate.matches(text, &text.to_lowercase())
    }
}

/// One agent's rules, highest priority first.
#[derive(Debug)]
pub struct AgentRules {
    rules: Vec<Rule>,
}

impl AgentRules {
    pub fn verdict(&self, screen: Screen<'_>) -> Verdict {
        match self.rules.iter().find(|rule| rule.matches(screen)) {
            Some(rule) => rule.verdict.clone(),
            None => Verdict::NoMatch,
        }
    }
}

/// Every agent's rules, by the names its program goes by.
#[derive(Debug, Clone, Default)]
pub struct ScreenRules {
    agents: HashMap<String, Arc<AgentRules>>,
}

impl ScreenRules {
    /// No rules for any agent.
    pub fn none() -> Self {
        Self::default()
    }

    pub fn bundled() -> Self {
        let mut rules = Self::none();
        for file in BUNDLED {
            rules.add(file).expect("bundled rules are valid (tested)");
        }
        rules
    }

    /// The bundled rules with every `*.toml` of `directory` over them. Files that cannot be
    /// used are reported and leave the agent's rules as they were; a missing directory adds
    /// nothing.
    pub fn load(directory: &Path) -> (Self, Vec<RulesError>) {
        let mut rules = Self::bundled();
        let mut errors = Vec::new();
        let read = |path: &Path, source| RulesError::Read { path: path.to_owned(), source };
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return (rules, errors),
            Err(error) => return (rules, vec![read(directory, error)]),
        };
        let mut files = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) => files.push(entry.path()),
                Err(error) => errors.push(read(directory, error)),
            }
        }
        files.retain(|path| path.extension().is_some_and(|extension| extension == "toml"));
        files.sort();
        for path in files {
            match std::fs::read_to_string(&path) {
                Ok(file) => match rules.add(&file) {
                    Ok(()) => tracing::info!(?path, "agent detection rules loaded"),
                    Err(source) => errors.push(RulesError::Invalid { path, source }),
                },
                Err(error) => errors.push(read(&path, error)),
            }
        }
        (rules, errors)
    }

    fn add(&mut self, file: &str) -> Result<(), InvalidRules> {
        let file: ManifestFile = toml::from_str(file)?;
        if file.min_engine_version > ENGINE_VERSION {
            return Err(InvalidRules::Engine(file.min_engine_version));
        }
        let mut rules = file.rules.into_iter().map(Rule::compile).collect::<Result<Vec<_>, _>>()?;
        // Stable: the first of equals stays first.
        rules.sort_by_key(|rule| std::cmp::Reverse(rule.priority));
        let rules = Arc::new(AgentRules { rules });
        for name in std::iter::once(file.id).chain(file.aliases) {
            self.agents.insert(name, rules.clone());
        }
        Ok(())
    }

    /// One agent's rules from its file.
    #[cfg(test)]
    pub(crate) fn agent(file: &str) -> Arc<AgentRules> {
        let mut rules = Self::none();
        rules.add(file).unwrap_or_else(|error| panic!("{error}"));
        rules.agents.into_values().next().expect("a file names its agent")
    }

    /// The rules of the agent that `command` (an AI harness's) runs: its first word that is
    /// neither `env` nor a variable assignment, by the program's name.
    pub fn for_command(&self, command: &str) -> Option<Arc<AgentRules>> {
        let name = command
            .split_whitespace()
            .filter(|word| !is_assignment(word))
            .map(|program| program.rsplit('/').next().unwrap_or(program))
            .find(|name| *name != "env")?;
        self.agents.get(name).cloned()
    }
}

/// `NAME=value` before a program.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.bytes().all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
    })
}

#[cfg(test)]
mod tests;
