use std::io::Read;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};

/// A tracker and docs store in one SQLite file.
#[derive(Parser)]
#[command(name = "rt", version)]
pub struct Cli {
    /// Print results as JSON
    #[arg(long, global = true)]
    pub json: bool,
    /// Global config file [default: ~/.config/rustracker/config.yaml]
    #[arg(long, global = true, value_name = "PATH", env = "RUSTRACKER_CONFIG")]
    pub config: Option<PathBuf>,
    /// Database file, overriding the config (`summary` accepts several, given together)
    #[arg(long, global = true, value_name = "PATH")]
    pub db: Vec<PathBuf>,
    /// Name recorded on events, overriding the config
    #[arg(long, global = true, value_name = "NAME")]
    pub actor: Option<String>,
    /// Apply config changes to the database without asking
    #[arg(long, global = true)]
    pub yes: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Write the example global config if absent
    Init,
    /// Create an entity
    New(NewArgs),
    /// Show an entity
    Get(GetArgs),
    /// List entities
    List(ListArgs),
    /// Change title, fields or body
    Edit(EditArgs),
    /// Move an entity to another state
    Move(MoveArgs),
    /// Move the oldest eligible entity and return it
    Claim(ClaimArgs),
    /// Link two entities
    Link(LinkArgs),
    /// Remove a link
    Unlink(LinkArgs),
    /// Show links from and to an entity
    Refs(IdArgs),
    /// Comment on an entity
    Comment(CommentArgs),
    /// Search titles, bodies, fields and comments
    Search(SearchArgs),
    /// Manage embeddings
    Embed {
        #[command(subcommand)]
        command: EmbedCommand,
    },
    /// Count entities by state, without writing to the database
    Summary(SummaryArgs),
    /// Show events
    Log(LogArgs),
    /// Compare an entity at two points in its history
    Diff(DiffArgs),
    /// Fold old events into snapshots
    Compact(CompactArgs),
    /// Rebuild the read tables from events
    Rebuild,
    /// Run write commands from stdin in one transaction
    Batch,
    /// Store JSON values such as heartbeats and leases
    Kv {
        #[command(subcommand)]
        command: KvCommand,
    },
}

#[derive(Subcommand)]
pub enum KvCommand {
    /// Set a key to a JSON value
    Set(KvSetArgs),
    /// Show a key
    Get { key: String },
    /// Remove a key
    Delete { key: String },
    /// List keys
    List {
        #[arg(long, default_value = "")]
        prefix: String,
    },
}

#[derive(Args)]
pub struct KvSetArgs {
    pub key: String,
    #[arg(value_name = "JSON", value_parser = json_value, allow_hyphen_values = true)]
    pub value: serde_json::Value,
    /// Expire after this long, such as 30s or 1h30m
    #[arg(long, value_name = "DURATION", value_parser = crate::kv::ttl)]
    pub ttl: Option<jiff::SignedDuration>,
    /// Only if the key does not exist; exit 3 otherwise
    #[arg(long, conflicts_with = "if_value")]
    pub if_absent: bool,
    /// Only if the key has this value; exit 3 otherwise
    #[arg(long, value_name = "JSON", value_parser = json_value, allow_hyphen_values = true)]
    pub if_value: Option<serde_json::Value>,
}

#[derive(Subcommand)]
pub enum EmbedCommand {
    /// Compute missing vectors
    Sync,
    /// Embed this entity regardless of its type's setting
    Enable(IdArgs),
    /// Never embed this entity
    Disable(IdArgs),
}

#[derive(Args)]
pub struct IdArgs {
    pub id: String,
}

#[derive(Args, Default)]
#[group(multiple = false)]
pub struct BodyArgs {
    /// Body text
    #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
    pub body: Option<String>,
    /// Read the body from a file (`-` for stdin)
    #[arg(long, value_name = "PATH")]
    pub body_file: Option<PathBuf>,
}

impl BodyArgs {
    pub fn read(self) -> Result<Option<String>> {
        match self.body_file {
            None => Ok(self.body),
            Some(path) if path.as_os_str() == "-" => {
                let mut text = String::new();
                std::io::stdin()
                    .read_to_string(&mut text)
                    .context("cannot read body from stdin")?;
                Ok(Some(text))
            }
            Some(path) => std::fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))
                .map(Some),
        }
    }
}

#[derive(Args)]
pub struct NewArgs {
    #[arg(value_name = "TYPE")]
    pub type_name: String,
    #[arg(long, allow_hyphen_values = true)]
    pub title: String,
    /// Set a field (repeatable)
    #[arg(long = "field", value_name = "KEY=VALUE", value_parser = key_value)]
    pub fields: Vec<(String, String)>,
    #[command(flatten)]
    pub body: BodyArgs,
    /// Original creation time (RFC 3339)
    #[arg(long, value_name = "TIME", value_parser = timestamp)]
    pub created_at: Option<String>,
}

#[derive(Args)]
pub struct GetArgs {
    pub id: String,
    /// Include linked entities up to N hops away
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub context: usize,
}

#[derive(Args)]
pub struct ListArgs {
    #[arg(long = "type", value_name = "TYPE")]
    pub type_name: Option<String>,
    #[arg(long)]
    pub kind: Option<crate::config::Kind>,
    /// State; `ready` also matches every `ready/*`
    #[arg(long)]
    pub state: Option<String>,
    /// Match a field value (repeatable)
    #[arg(long = "where", value_name = "KEY=VALUE", value_parser = key_value)]
    pub filters: Vec<(String, String)>,
    /// Apply a view from the config
    #[arg(long)]
    pub view: Option<String>,
}

#[derive(Args)]
pub struct EditArgs {
    pub id: String,
    /// The version you read; fails if the entity has changed since
    #[arg(long, value_name = "N")]
    pub version: i64,
    #[arg(long, allow_hyphen_values = true)]
    pub title: Option<String>,
    /// Set a field (repeatable)
    #[arg(long = "field", value_name = "KEY=VALUE", value_parser = key_value)]
    pub fields: Vec<(String, String)>,
    #[command(flatten)]
    pub body: BodyArgs,
}

#[derive(Args)]
pub struct MoveArgs {
    pub id: String,
    pub state: String,
    /// The version you read; fails if the entity has changed since
    #[arg(long, value_name = "N", required_unless_present_any = ["idempotent", "from"])]
    pub version: Option<i64>,
    /// Succeed without writing if the entity is already in the state
    #[arg(long)]
    pub idempotent: bool,
    /// Only move from one of these states (comma-separated); exit 3 otherwise
    #[arg(long, value_name = "STATE", value_delimiter = ',')]
    pub from: Vec<String>,
}

#[derive(Args)]
pub struct ClaimArgs {
    #[arg(long = "type", value_name = "TYPE")]
    pub type_name: Option<String>,
    /// States to claim from (comma-separated)
    #[arg(long, value_name = "STATE", value_delimiter = ',', required = true)]
    pub from: Vec<String>,
    /// State to move the claimed entity to
    #[arg(long, value_name = "STATE")]
    pub to: String,
    /// Match a field value (repeatable)
    #[arg(long = "where", value_name = "KEY=VALUE", value_parser = key_value)]
    pub filters: Vec<(String, String)>,
}

#[derive(Args)]
pub struct LinkArgs {
    pub src: String,
    pub rel: String,
    pub dst: String,
}

#[derive(Args)]
pub struct CommentArgs {
    pub id: String,
    #[arg(allow_hyphen_values = true)]
    pub text: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum)]
pub enum SearchMode {
    Fts,
    Vec,
    Hybrid,
}

#[derive(Args)]
pub struct SearchArgs {
    #[arg(allow_hyphen_values = true)]
    pub query: String,
    #[arg(long, default_value = "hybrid")]
    pub mode: SearchMode,
    #[arg(long = "type", value_name = "TYPE")]
    pub type_name: Option<String>,
    #[arg(long, value_name = "N", default_value_t = 10)]
    pub limit: usize,
}

#[derive(Args)]
pub struct SummaryArgs {
    #[arg(long = "type", value_name = "TYPE")]
    pub type_name: Option<String>,
    /// List the entities in these states under a name (repeatable)
    #[arg(long = "group", value_name = "NAME=STATE[,STATE...]", value_parser = group)]
    pub groups: Vec<(String, Vec<String>)>,
    /// Summarize every database that matches (repeatable)
    #[arg(long = "db-glob", value_name = "PATTERN")]
    pub db_globs: Vec<String>,
}

#[derive(Args)]
pub struct LogArgs {
    pub id: Option<String>,
}

#[derive(Args)]
pub struct DiffArgs {
    pub id: String,
    pub seq1: i64,
    pub seq2: i64,
}

#[derive(Args)]
pub struct CompactArgs {
    /// Fold events up to this seq or before this date [default: all]
    #[arg(long, value_name = "SEQ|DATE")]
    pub before: Option<String>,
    /// Shrink the database file afterwards
    #[arg(long)]
    pub vacuum: bool,
}

fn key_value(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .ok_or_else(|| "expected KEY=VALUE".to_string())
}

fn group(s: &str) -> Result<(String, Vec<String>), String> {
    match s.split_once('=') {
        Some((name, states)) if !name.is_empty() && !states.is_empty() => Ok((
            name.to_string(),
            states.split(',').map(String::from).collect(),
        )),
        _ => Err("expected NAME=STATE[,STATE...]".to_string()),
    }
}

fn json_value(s: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(s).map_err(|err| format!("expected JSON: {err}"))
}

fn timestamp(s: &str) -> Result<String, String> {
    s.parse::<jiff::Timestamp>()
        .map(|ts| format!("{ts:.3}"))
        .map_err(|err| format!("expected an RFC 3339 time: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn text_may_start_with_a_hyphen() {
        let cli = Cli::parse_from(["rt", "comment", "T-1", "--json", "- item"]);
        assert!(cli.json);
        let Command::Comment(args) = cli.command else {
            panic!()
        };
        assert_eq!(args.text, "- item");
        Cli::parse_from([
            "rt",
            "edit",
            "T-1",
            "--version",
            "2",
            "--body",
            "- item",
            "--json",
        ]);
    }
}
