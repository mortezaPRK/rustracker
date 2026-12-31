//! Operational metadata such as heartbeats and leases. It is not part of the history.

use anyhow::{Context, Result, bail, ensure};
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use serde_json::{Value, json};

use crate::cli::{KvCommand, KvSetArgs};
use crate::{Conflict, emit};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS kv (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    expires_at TEXT
);
CREATE INDEX IF NOT EXISTS kv_expires ON kv(expires_at) WHERE expires_at IS NOT NULL;
";

/// Timestamps have a fixed width, so they compare as text.
const LIVE: &str = "(expires_at IS NULL OR expires_at > ?1)";

#[derive(Serialize)]
struct Entry {
    key: String,
    value: Value,
    updated_at: String,
    expires_at: Option<String>,
}

pub fn run(conn: &mut Connection, command: KvCommand, json: bool) -> Result<()> {
    match command {
        KvCommand::Set(args) => {
            let entry = set(conn, args)?;
            emit(json, &entry, || line(&entry))
        }
        KvCommand::Get { key } => {
            let entry = find(conn, &key, &now())?.with_context(|| format!("no key `{key}`"))?;
            emit(json, &entry, || entry.value.to_string())
        }
        KvCommand::Delete { key } => {
            let sql = format!("DELETE FROM kv WHERE {LIVE} AND key = ?2");
            let deleted = conn.execute(&sql, [&now(), &key])? > 0;
            emit(json, &json!({ "key": key, "deleted": deleted }), || {
                let verb = if deleted { "deleted" } else { "no key" };
                format!("{verb} {key}")
            })
        }
        KvCommand::List { prefix } => {
            let entries = list(conn, &prefix)?;
            emit(json, &entries, || {
                entries.iter().map(line).collect::<Vec<_>>().join("\n")
            })
        }
    }
}

fn set(conn: &mut Connection, args: KvSetArgs) -> Result<Entry> {
    let KvSetArgs {
        key,
        value,
        ttl,
        if_absent,
        if_value,
    } = args;
    ensure!(!key.is_empty(), "the key is empty");
    let tx = conn.transaction()?;
    // Read the clock under the write lock, so that a lease cannot expire while waiting for it.
    let time = Timestamp::now();
    let updated_at = format!("{time:.3}");
    let expires_at = ttl
        .map(|ttl| time.checked_add(ttl).map(|t| format!("{t:.3}")))
        .transpose()
        .context("--ttl is too long")?;

    if if_absent || if_value.is_some() {
        let current = find(&tx, &key, &updated_at)?.map(|e| e.value);
        let holds = match &if_value {
            Some(expected) => current.as_ref() == Some(expected),
            None => current.is_none(),
        };
        if !holds {
            let problem = match (&current, if_absent) {
                (Some(_), true) => "already exists",
                (Some(_), false) => "has another value",
                (None, _) => "does not exist",
            };
            bail!(Conflict {
                message: format!("conflict: key `{key}` {problem}; nothing was changed"),
                details: json!({ "key": key, "current_value": current }),
            });
        }
    }

    tx.execute("DELETE FROM kv WHERE expires_at <= ?1", [&updated_at])?;
    tx.execute(
        "INSERT OR REPLACE INTO kv (key, value, updated_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
        params![key, value.to_string(), updated_at, expires_at],
    )?;
    tx.commit()?;
    Ok(Entry {
        key,
        value,
        updated_at,
        expires_at,
    })
}

fn now() -> String {
    format!("{:.3}", Timestamp::now())
}

fn entry(row: &Row) -> Result<Entry> {
    let value: String = row.get(1)?;
    Ok(Entry {
        key: row.get(0)?,
        value: serde_json::from_str(&value)?,
        updated_at: row.get(2)?,
        expires_at: row.get(3)?,
    })
}

fn find(conn: &Connection, key: &str, now: &str) -> Result<Option<Entry>> {
    let sql =
        format!("SELECT key, value, updated_at, expires_at FROM kv WHERE {LIVE} AND key = ?2");
    conn.query_row(&sql, [now, key], |row| Ok(entry(row)))
        .optional()?
        .transpose()
}

fn list(conn: &Connection, prefix: &str) -> Result<Vec<Entry>> {
    // Not `LIKE`, which ignores case and treats `_` as a wildcard.
    let sql = format!(
        "SELECT key, value, updated_at, expires_at FROM kv
         WHERE {LIVE} AND substr(key, 1, length(?2)) = ?2 ORDER BY key"
    );
    conn.prepare(&sql)?
        .query_map([&now(), prefix], |row| Ok(entry(row)))?
        .map(|e| e?)
        .collect()
}

fn line(entry: &Entry) -> String {
    format!("{} {}", entry.key, entry.value)
}

pub fn ttl(text: &str) -> Result<SignedDuration, String> {
    let ttl: SignedDuration = text
        .parse()
        .map_err(|err| format!("expected a duration such as 30s or 1h30m: {err}"))?;
    if ttl.is_positive() {
        Ok(ttl)
    } else {
        Err("the duration must be positive".to_string())
    }
}
