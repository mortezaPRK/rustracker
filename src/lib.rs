pub mod batch;
pub mod cli;
pub mod config;
pub mod db;
pub mod entities;
pub mod event;
pub mod history;
pub mod kv;
pub mod schema;
pub mod search;
pub mod summary;

use std::io::{ErrorKind, Write};

use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde::Serialize;

use cli::{Cli, Command, EmbedCommand};
use config::Config;

/// Everything a command needs. `conn.transaction()` starts with `BEGIN IMMEDIATE`.
pub struct Ctx {
    pub config: Config,
    pub conn: Connection,
    pub schema: schema::Change,
    pub actor: String,
    pub json: bool,
}

/// A precondition of a write did not hold, usually because another process got there first.
/// `rt` exits with code 3.
#[derive(Debug)]
pub struct Conflict {
    pub message: String,
    /// Added to the `--json` error document.
    pub details: serde_json::Value,
}

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Conflict {}

/// Print a command's result to stdout: one JSON document with `--json`, otherwise text.
/// Everything else (warnings, prompts, errors) goes to stderr.
pub fn emit(json: bool, value: &impl Serialize, text: impl FnOnce() -> String) -> Result<()> {
    let out = if json {
        serde_json::to_string_pretty(value)?
    } else {
        text()
    };
    let mut stdout = std::io::stdout().lock();
    // Only the final newline is redundant: a diff may end in meaningful whitespace.
    let out = out.strip_suffix('\n').unwrap_or(&out);
    match writeln!(stdout, "{out}").and_then(|()| stdout.flush()) {
        // The reader has seen enough (`rt list | head`).
        Err(e) if e.kind() != ErrorKind::BrokenPipe => Err(e).context("cannot write the output"),
        _ => Ok(()),
    }
}

pub fn run(cli: Cli) -> Result<()> {
    let json = cli.json;
    if let Command::Init = cli.command {
        return config::init(cli.config.as_deref(), json);
    }

    let config = config::load(cli.config.as_deref())?;
    let mut dbs = cli.db;
    if let Command::Summary(args) = cli.command {
        return summary::run(&config, dbs, args, json);
    }
    ensure!(dbs.len() <= 1, "only `summary` accepts several --db");
    let path = dbs
        .pop()
        .or_else(|| config.db.clone())
        .context("no database: set `db` in the config or pass --db")?;
    // Keys are not events and do not depend on the schema, so neither an actor nor it matters.
    if let Command::Kv { command } = cli.command {
        return kv::run(&mut db::open(&path)?, command, json);
    }
    let actor = cli
        .actor
        .or_else(|| config.actor.clone())
        .or_else(|| std::env::var("USER").ok())
        .context("no actor: set `actor` in the config or pass --actor")?;
    let mut conn = db::open(&path)?;
    let change = schema::check(&conn, &config, cli.yes, json)?;
    // `edit`, `move`, `claim` and `batch` apply it along with their own write, so a failure changes nothing.
    if !matches!(
        cli.command,
        Command::Edit(_) | Command::Move(_) | Command::Claim(_) | Command::Batch
    ) {
        schema::apply(&mut conn, &config, &change, &actor)?;
    }

    let ctx = &mut Ctx {
        config,
        conn,
        schema: change,
        actor,
        json,
    };
    match cli.command {
        Command::Init | Command::Kv { .. } | Command::Summary(_) => unreachable!(),
        Command::New(args) => entities::new(ctx, args),
        Command::Get(args) => entities::get(ctx, args),
        Command::List(args) => entities::list(ctx, args),
        Command::Edit(args) => entities::edit(ctx, args),
        Command::Move(args) => entities::move_state(ctx, args),
        Command::Claim(args) => entities::claim(ctx, args),
        Command::Link(args) => entities::link(ctx, args),
        Command::Unlink(args) => entities::unlink(ctx, args),
        Command::Refs(args) => entities::refs(ctx, args),
        Command::Comment(args) => entities::comment(ctx, args),
        Command::Search(args) => search::search(ctx, args),
        Command::Embed { command } => match command {
            EmbedCommand::Sync => search::embed_sync(ctx),
            EmbedCommand::Enable(args) => search::embed_set(ctx, args, true),
            EmbedCommand::Disable(args) => search::embed_set(ctx, args, false),
        },
        Command::Batch => batch::run(ctx),
        Command::Log(args) => history::log(ctx, args),
        Command::Diff(args) => history::diff(ctx, args),
        Command::Compact(args) => history::compact(ctx, args),
        Command::Rebuild => {
            let tx = schema::write(&mut ctx.conn, &ctx.schema.hash)?;
            let (events, entities) = db::rebuild(&tx)?;
            // The tables may have been recreated without their field indexes.
            db::sync_indexes(&tx, &ctx.config)?;
            tx.commit()?;
            let value = serde_json::json!({ "events": events, "entities": entities });
            emit(json, &value, || {
                format!("rebuilt {entities} entities from {events} events")
            })
        }
    }
}
