//! Detects config changes that affect the data already in the database.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Write};

use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction};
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
) -> Result<String> {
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

    let previous = applied(conn)?;
    if let Some((old_hash, old_schema)) = &previous {
        if *old_hash == hash {
            return Ok(hash);
        }
        let mut lines = Vec::new();
        diff("", old_schema, &schema, &mut lines);
        let entities = db::all(conn)?;
        lines.extend(incompatible(config, &entities));
        let duplicates = duplicates(config, &entities);
        ensure!(
            duplicates.is_empty(),
            "config cannot be applied, existing values are not unique:\n{}\n\
             revert the config, change those values, then apply it again",
            duplicates.join("\n")
        );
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

    // Prompt without holding the write lock, then verify the answer still applies.
    let tx = conn.transaction()?;
    let current = applied(&tx)?;
    if current
        .as_ref()
        .is_some_and(|(current, _)| *current == hash)
    {
        return Ok(hash);
    }
    ensure!(
        current == previous,
        "config changed concurrently; rerun the command"
    );
    db::append(
        &tx,
        actor,
        None,
        Payload::ConfigUpdated {
            hash: hash.clone(),
            schema,
        },
    )?;
    db::sync_indexes(&tx, config)?;
    tx.commit()?;
    Ok(hash)
}

/// A write that uses the config must still be using the schema applied at startup.
pub fn write<'a>(conn: &'a mut Connection, hash: &str) -> Result<Transaction<'a>> {
    let tx = conn.transaction()?;
    ensure!(
        applied(&tx)?.is_some_and(|(current, _)| current == hash),
        "config changed concurrently; rerun the command"
    );
    Ok(tx)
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

/// Values that break a `unique` field.
fn duplicates(config: &Config, entities: &[Entity]) -> Vec<String> {
    let mut holders: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for e in entities {
        let Some(ty) = config.types.get(&e.type_name) else {
            continue;
        };
        for (field, value) in &e.fields {
            if ty.fields.get(field).is_some_and(|f| f.unique) {
                let key = format!("`{field}` of `{}` is {value}", e.type_name);
                holders.entry(key).or_default().push(&e.id);
            }
        }
    }
    holders
        .into_iter()
        .filter(|(_, ids)| ids.len() > 1)
        .map(|(key, ids)| format!("  {key} in {}", ids.join(", ")))
        .collect()
}

/// Warnings about existing entities that no longer fit the config.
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
        for (field, value) in &e.fields {
            match ty.fields.get(field) {
                None => add(format!("field `{field}` of `{name}` no longer exists")),
                Some(definition) if definition.check(value).is_err() => {
                    add(format!("field `{field}` of `{name}` has an invalid value"));
                }
                Some(_) => {}
            }
        }
        for (field, definition) in &ty.fields {
            if definition.required && definition.default.is_none() && !e.fields.contains_key(field)
            {
                add(format!("required field `{field}` of `{name}` is missing"));
            }
        }
    }
    problems
        .into_iter()
        .map(|(problem, ids)| format!("warning: {problem}, used by {}", ids.join(", ")))
        .collect()
}
