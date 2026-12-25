use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::entities::to_text;
use crate::event::Entity;

pub const EXAMPLE: &str = include_str!("example-config.yaml");
const SCHEMA_KEYS: [&str; 4] = ["relations", "workflows", "types", "views"];

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub db: Option<PathBuf>,
    pub actor: Option<String>,
    pub inline_refs: Option<String>,
    pub embeddings: Option<Embeddings>,
    pub relations: BTreeMap<String, Relation>,
    pub workflows: BTreeMap<String, Workflow>,
    pub types: BTreeMap<String, EntityType>,
    pub views: BTreeMap<String, View>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "provider", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Embeddings {
    OpenaiCompat {
        endpoint: String,
        model: String,
        api_key_env: Option<String>,
    },
    Command {
        command: Vec<String>,
        model: Option<String>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relation {
    pub from: Vec<String>,
    pub to: Vec<String>,
    #[serde(default)]
    pub symmetric: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    pub initial: String,
    pub states: BTreeMap<String, State>,
    #[serde(default)]
    pub transitions: Vec<Transition>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    #[serde(default)]
    pub substates: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    pub from: String,
    #[serde(deserialize_with = "one_or_many")]
    pub to: Vec<String>,
    #[serde(default)]
    pub guards: Vec<Guard>,
}

/// Every entity linking here through `incoming_rel` must be in one of these states.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Guard {
    pub incoming_rel: String,
    pub must_be_in: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Tracker,
    Doc,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntityType {
    pub kind: Kind,
    pub prefix: Option<String>,
    pub workflow: Option<String>,
    #[serde(default)]
    pub embed: bool,
    #[serde(default)]
    pub fields: BTreeMap<String, Field>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    #[serde(rename = "type")]
    pub ty: FieldType,
    #[serde(default)]
    pub values: Vec<String>,
    #[serde(default)]
    pub required: bool,
    /// No two entities of the type may share a value. Implies an index.
    // Skipped when false, so that schemas without it keep their hash.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unique: bool,
    /// Speeds up filtering on the field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub index: bool,
    pub default: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldType {
    String,
    Int,
    Float,
    Bool,
    Date,
    Enum,
    Ref,
    List(Box<FieldType>),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    #[serde(rename = "type")]
    pub type_name: Option<String>,
    pub state: Option<String>,
    #[serde(rename = "where", default)]
    pub filters: BTreeMap<String, Value>,
    pub can_transition_to: Option<String>,
}

impl FromStr for FieldType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s {
            "string" => Self::String,
            "int" => Self::Int,
            "float" => Self::Float,
            "bool" => Self::Bool,
            "date" => Self::Date,
            "enum" => Self::Enum,
            "ref" => Self::Ref,
            _ => match s.strip_prefix("list<").and_then(|s| s.strip_suffix('>')) {
                Some(inner) => Self::List(Box::new(inner.parse()?)),
                None => return Err(format!("unknown field type `{s}`")),
            },
        })
    }
}

impl fmt::Display for FieldType {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::String => f.write_str("string"),
            Self::Int => f.write_str("int"),
            Self::Float => f.write_str("float"),
            Self::Bool => f.write_str("bool"),
            Self::Date => f.write_str("date"),
            Self::Enum => f.write_str("enum"),
            Self::Ref => f.write_str("ref"),
            Self::List(inner) => write!(f, "list<{inner}>"),
        }
    }
}

impl Serialize for FieldType {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for FieldType {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

fn one_or_many<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}

/// `ready` and `ready/*` both match `ready` and all its substates.
pub fn state_matches(pattern: &str, state: &str) -> bool {
    let pattern = pattern.strip_suffix("/*").unwrap_or(pattern);
    state
        .strip_prefix(pattern)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

impl Workflow {
    /// Full names of every state an entity can be in, e.g. `ready/blocked`.
    pub fn states(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (name, state) in &self.states {
            if state.substates.is_empty() {
                out.push(name.clone());
            }
            out.extend(state.substates.iter().map(|sub| format!("{name}/{sub}")));
        }
        out
    }

    fn check_pattern(&self, pattern: &str) -> Result<()> {
        ensure!(
            self.states().iter().any(|s| state_matches(pattern, s)),
            "unknown state `{pattern}`"
        );
        Ok(())
    }
}

impl Config {
    pub fn entity_type(&self, name: &str) -> Result<&EntityType> {
        self.types.get(name).with_context(|| {
            let known: Vec<_> = self.types.keys().map(String::as_str).collect();
            format!("unknown type `{name}` (known: {})", known.join(", "))
        })
    }

    pub fn workflow_of(&self, type_name: &str) -> Option<&Workflow> {
        let name = self.types.get(type_name)?.workflow.as_ref()?;
        self.workflows.get(name)
    }

    /// Whether `state` is one the type's current workflow defines.
    pub fn has_state(&self, type_name: &str, state: &str) -> bool {
        self.workflow_of(type_name)
            .is_some_and(|w| w.states().iter().any(|s| s == state))
    }

    /// A type that no longer has a workflow has no state, whatever its history says.
    pub fn hide_stale_state(&self, entity: &mut Entity) {
        if self
            .types
            .get(&entity.type_name)
            .is_some_and(|t| t.workflow.is_none())
        {
            entity.state = None;
        }
    }

    pub fn prefix_of(&self, type_name: &str) -> String {
        self.types
            .get(type_name)
            .and_then(|t| t.prefix.clone())
            .unwrap_or_else(|| type_name.to_uppercase())
    }

    fn validate(&self) -> Result<()> {
        for (name, rel) in &self.relations {
            for ty in rel.from.iter().chain(&rel.to) {
                self.entity_type(ty)
                    .with_context(|| format!("relations.{name}"))?;
            }
        }
        if let Some(rel) = &self.inline_refs {
            ensure!(
                self.relations.contains_key(rel),
                "inline_refs: unknown relation `{rel}`"
            );
        }
        let mut prefixes = HashMap::new();
        for (name, ty) in &self.types {
            validate_type(self, ty).with_context(|| format!("types.{name}"))?;
            let prefix = self.prefix_of(name);
            if let Some(other) = prefixes.insert(prefix.clone(), name) {
                bail!("types.{name}: prefix `{prefix}` is already used by `{other}`");
            }
        }
        for (name, workflow) in &self.workflows {
            self.validate_workflow(workflow)
                .with_context(|| format!("workflows.{name}"))?;
        }
        for (name, view) in &self.views {
            self.validate_view(view)
                .with_context(|| format!("views.{name}"))?;
        }
        Ok(())
    }

    fn validate_workflow(&self, workflow: &Workflow) -> Result<()> {
        ensure!(
            workflow.states().contains(&workflow.initial),
            "initial: unknown state `{}`",
            workflow.initial
        );
        for (i, transition) in workflow.transitions.iter().enumerate() {
            let at = || format!("transitions[{i}]");
            workflow.check_pattern(&transition.from).with_context(at)?;
            for to in &transition.to {
                workflow.check_pattern(to).with_context(at)?;
            }
            for guard in &transition.guards {
                self.validate_guard(guard).with_context(at)?;
            }
        }
        Ok(())
    }

    fn validate_guard(&self, guard: &Guard) -> Result<()> {
        let rel = &guard.incoming_rel;
        let relation = self
            .relations
            .get(rel)
            .with_context(|| format!("guard: unknown relation `{rel}`"))?;
        // A symmetric link is followed from either end, so both sides can be the one guarded on.
        let mut types = relation.from.clone();
        if relation.symmetric {
            types.extend(relation.to.clone());
        }
        for pattern in &guard.must_be_in {
            self.check_state(&types, pattern).context("guard")?;
        }
        Ok(())
    }

    pub fn validate_view(&self, view: &View) -> Result<()> {
        let types = match &view.type_name {
            Some(name) => {
                self.entity_type(name)?;
                vec![name.clone()]
            }
            None => self.types.keys().cloned().collect(),
        };
        for pattern in view.state.iter().chain(&view.can_transition_to) {
            self.check_state(&types, pattern)?;
        }
        for (name, value) in &view.filters {
            let mut checks = types
                .iter()
                .filter_map(|t| self.types[t].fields.get(name))
                .map(|field| field.parse(&to_text(value)))
                .collect::<Vec<_>>();
            if !checks.iter().any(Result::is_ok) {
                let unknown = || anyhow!("unknown field `{name}`");
                let err = checks.pop().and_then(Result::err).unwrap_or_else(unknown);
                return Err(err.context(format!("where: {name}")));
            }
        }
        Ok(())
    }

    /// The pattern must match a state of at least one of the types.
    fn check_state(&self, types: &[String], pattern: &str) -> Result<()> {
        ensure!(
            types
                .iter()
                .filter_map(|t| self.workflow_of(t))
                .any(|w| w.check_pattern(pattern).is_ok()),
            "unknown state `{pattern}`"
        );
        Ok(())
    }
}

fn validate_type(config: &Config, ty: &EntityType) -> Result<()> {
    if let Some(workflow) = &ty.workflow {
        ensure!(
            config.workflows.contains_key(workflow),
            "unknown workflow `{workflow}`"
        );
    }
    for (name, field) in &ty.fields {
        let mut inner = &field.ty;
        while let FieldType::List(item) = inner {
            inner = item;
        }
        ensure!(
            (*inner == FieldType::Enum) != field.values.is_empty(),
            "fields.{name}: `values` is required for enum fields and only allowed there"
        );
        if field.unique || field.index {
            ensure!(
                !matches!(field.ty, FieldType::List(_)),
                "fields.{name}: list fields cannot be `unique` or `index`"
            );
            ensure!(
                name.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "fields.{name}: indexed field names may only contain letters, digits, `_` and `-`"
            );
        }
        ensure!(
            !(field.unique && field.default.is_some()),
            "fields.{name}: a `unique` field cannot have a `default`"
        );
        if let Some(default) = &field.default {
            field
                .check(default)
                .with_context(|| format!("fields.{name}: default"))?;
        }
    }
    Ok(())
}

fn global_path(path: Option<&Path>) -> Result<PathBuf> {
    match path {
        Some(path) => Ok(path.to_path_buf()),
        None => Ok(home()?.join(".config/rustracker/config.yaml")),
    }
}

fn home() -> Result<PathBuf> {
    std::env::home_dir().context("cannot find the home directory")
}

/// `path` replaces the default global config; a local `rustracker.yaml` still applies on top.
pub fn load(path: Option<&Path>) -> Result<Config> {
    let global = global_path(path)?;
    ensure!(
        global.exists(),
        "no config at {}; run `rt init` to create it",
        global.display()
    );
    let mut merged = read_file(&global)?;

    let cwd = std::env::current_dir()?;
    let local = cwd
        .ancestors()
        .map(|dir| dir.join("rustracker.yaml"))
        .find(|p| p.is_file());
    if let Some(local) = &local {
        let map = read_file(local)?;
        if let Some(key) = SCHEMA_KEYS.iter().find(|k| map.contains_key(**k)) {
            ensure!(
                map.contains_key("db"),
                "{}: defines `{key}`, so it must also set `db`",
                local.display()
            );
        }
        merged.extend(map);
    }

    let source = match &local {
        Some(local) => format!(
            "invalid config ({} + {})",
            global.display(),
            local.display()
        ),
        None => format!("invalid config ({})", global.display()),
    };
    let config: Config =
        serde_json::from_value(Value::Object(merged)).with_context(|| source.clone())?;
    config.validate().context(source)?;
    Ok(config)
}

fn read_file(path: &Path) -> Result<Map<String, Value>> {
    let at = || format!("cannot load config {}", path.display());
    let text = std::fs::read_to_string(path).with_context(at)?;
    // Parsed as `Config` first because those errors point at a line.
    serde_saphyr::from_str::<Config>(&text).with_context(at)?;
    let mut map: Map<String, Value> = serde_saphyr::from_str(&text).with_context(at)?;
    if let Some(Value::String(db)) = map.get_mut("db") {
        let full = match db.strip_prefix("~/") {
            Some(rest) => home()?.join(rest),
            None => std::path::absolute(path)?.with_file_name("").join(&*db),
        };
        *db = full.to_string_lossy().into_owned();
    }
    Ok(map)
}

pub fn init(path: Option<&Path>, json: bool) -> Result<()> {
    let path = global_path(path)?;
    let created = !path.exists();
    if created {
        let at = || format!("cannot write {}", path.display());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(at)?;
        }
        std::fs::write(&path, EXAMPLE).with_context(at)?;
    }
    let value = serde_json::json!({ "path": path, "created": created });
    crate::emit(json, &value, || {
        let verb = if created { "wrote" } else { "already exists:" };
        format!("{verb} {}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(yaml: &str) -> Result<()> {
        serde_saphyr::from_str::<Config>(yaml)?.validate()
    }

    /// Replace `from` in the example config and expect an error containing `error`.
    fn rejects(from: &str, to: &str, error: &str) {
        assert!(EXAMPLE.contains(from), "{from}");
        let err = check(&EXAMPLE.replacen(from, to, 1)).unwrap_err();
        assert!(format!("{err:#}").contains(error), "{err:#}");
    }

    #[test]
    fn example_is_valid_and_matches_the_spec() {
        check(EXAMPLE).unwrap();
        assert!(include_str!("../SPEC.md").contains(EXAMPLE));
    }

    #[test]
    fn invalid_configs_are_rejected() {
        rejects("actor:", "actr:", "actr");
        rejects("from: [ticket]", "from: [tickt]", "unknown type `tickt`");
        rejects(
            "inline_refs: relates_to",
            "inline_refs: x",
            "unknown relation `x`",
        );
        rejects("initial: draft", "initial: x", "unknown state `x`");
        rejects(
            "initial: ready/needs_decision",
            "initial: ready",
            "unknown state `ready`",
        );
        rejects(
            "to: [accepted, deprecated]",
            "to: nope",
            "unknown state `nope`",
        );
        rejects(
            "must_be_in: [done]",
            "must_be_in: [dne]",
            "unknown state `dne`",
        );
        rejects(
            "workflow: ticket_flow",
            "workflow: x",
            "unknown workflow `x`",
        );
        rejects("prefix: INB", "prefix: T", "prefix `T` is already used");
        rejects(
            "type: enum, values: [low, med, high]",
            "type: enum",
            "`values` is required",
        );
        rejects(
            "type: list<string>",
            "type: list<text>",
            "unknown field type `text`",
        );
        rejects(
            "where: { archived: false }",
            "where: { x: 1 }",
            "unknown field `x`",
        );
        rejects(
            "default: med",
            "default: med, unique: true",
            "cannot have a `default`",
        );
        rejects(
            "type: list<string>",
            "type: list<string>, index: true",
            "list fields cannot be",
        );
        rejects(
            "default: med",
            "default: x",
            "default: \"x\" is not a valid enum",
        );
        rejects(
            "where: { archived: false }",
            "where: { archived: 1 }",
            "1 is not a valid bool",
        );
        rejects(
            "can_transition_to: in_progress",
            "can_transition_to: x",
            "unknown state `x`",
        );
    }

    #[test]
    fn symmetric_guards_may_name_states_of_either_end() {
        let relation = "blocks:\n    from: [ticket]\n    to: [ticket]";
        let config = EXAMPLE
            .replacen(
                relation,
                "blocks:\n    from: [ticket]\n    to: [rfc]\n    symmetric: true",
                1,
            )
            .replacen("must_be_in: [done]", "must_be_in: [accepted]", 1);
        assert_ne!(config, EXAMPLE);
        check(&config).unwrap();
        assert!(check(&config.replacen("symmetric: true", "symmetric: false", 1)).is_err());
    }

    #[test]
    fn state_patterns() {
        assert!(state_matches("ready", "ready/blocked"));
        assert!(state_matches("ready/*", "ready/blocked"));
        assert!(state_matches("done", "done"));
        assert!(!state_matches("ready/blocked", "ready"));
        assert!(!state_matches("read", "ready"));
    }
}
