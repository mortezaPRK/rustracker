//! Detects config changes that affect the data already in the database.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Write};

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::db;
use crate::event::{Entity, Payload};

/// Compare the config with the one last applied to the database, and apply it if allowed.
pub fn sync(
    conn: &mut Connection,
    config: &Config,
    actor: &str,
    yes: bool,
    json: bool,
) -> Result<()> {
    let schema = json!({
        "relations": config.relations,
        "workflows": config.workflows,
        "types": config.types,
        "views": config.views,
    });
    let hash: String = Sha256::digest(schema.to_string())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    if let Some((old_hash, old_schema)) = applied(conn)? {
        if old_hash == hash {
            return Ok(());
        }
        let mut lines = Vec::new();
        diff("", &old_schema, &schema, &mut lines);
        lines.extend(incompatible(config, &db::all(conn)?));
        let summary = format!(
            "config differs from the one applied to this database:\n{}",
            lines.join("\n")
        );
        if !yes && (json || !std::io::stdin().is_terminal()) {
            bail!("{summary}\nrerun with --yes to apply it");
        }
        eprintln!("{summary}");
        if !yes && !confirm()? {
            bail!("config not applied");
        }
    }

    let tx = conn.transaction()?;
    db::append(&tx, actor, None, Payload::ConfigUpdated { hash, schema })?;
    tx.commit()?;
    Ok(())
}

fn applied(conn: &Connection) -> Result<Option<(String, Value)>> {
    let payload: Option<String> = conn
        .query_row(
            "SELECT payload FROM events WHERE kind = 'config_updated' ORDER BY seq DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(payload) = payload else {
        return Ok(None);
    };
    match db::parse_payload("config_updated", &payload)? {
        Payload::ConfigUpdated { hash, schema } => Ok(Some((hash, schema))),
        _ => unreachable!(),
    }
}

fn confirm() -> Result<bool> {
    eprint!("Apply to database? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

fn diff(path: &str, old: &Value, new: &Value, out: &mut Vec<String>) {
    match (old, new) {
        _ if old == new => {}
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                diff(&path, &old[key], &new[key], out);
            }
        }
        (Value::Null, _) => out.push(format!("  + {path}")),
        (_, Value::Null) => out.push(format!("  - {path}")),
        _ => out.push(format!("  ~ {path}: {old} -> {new}")),
    }
}

/// Warnings about entities using a type, state or field the config no longer has.
fn incompatible(config: &Config, entities: &[Entity]) -> Vec<String> {
    let mut problems: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for e in entities {
        let name = &e.type_name;
        let mut add = |problem| problems.entry(problem).or_default().push(&e.id);
        let Some(ty) = config.types.get(name) else {
            add(format!("type `{name}` no longer exists"));
            continue;
        };
        if let Some(state) = &e.state
            && !config
                .workflow_of(name)
                .is_some_and(|w| w.states().contains(state))
        {
            add(format!("state `{state}` of `{name}` no longer exists"));
        }
        for field in e.fields.keys().filter(|f| !ty.fields.contains_key(*f)) {
            add(format!("field `{field}` of `{name}` no longer exists"));
        }
    }
    problems
        .into_iter()
        .map(|(problem, ids)| format!("warning: {problem}, used by {}", ids.join(", ")))
        .collect()
}
