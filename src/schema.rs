//! Detects config changes that affect the data already in the database.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Write};

use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::db;
use crate::entities::referenced;
use crate::event::{Entity, Payload, fold};

/// The config of this command compared with the one applied to the database.
pub struct Change {
    pub hash: String,
    previous: Option<(String, Value)>,
    schema: Value,
    /// The warnings the user agreed to, if they were asked.
    agreed: Option<Vec<String>>,
}

/// Compare the config with the one last applied to the database, and apply it if allowed.
pub fn sync(
    conn: &mut Connection,
    config: &Config,
    actor: &str,
    yes: bool,
    json: bool,
) -> Result<String> {
    let change = check(conn, config, yes, json)?;
    apply(conn, config, &change, actor)?;
    Ok(change.hash)
}

/// Compare the config, and ask before anything would be changed. Nothing is written.
pub fn check(conn: &Connection, config: &Config, yes: bool, json: bool) -> Result<Change> {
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
    let mut agreed = None;
    if let Some((old_hash, old_schema)) = &previous
        && *old_hash != hash
    {
        let mut lines = Vec::new();
        diff("", old_schema, &schema, &mut lines);
        let warnings = incompatible(config, &entities(conn)?);
        lines.extend(warnings.iter().cloned());
        // Checked again when indexing, but this one spares a prompt that could only fail.
        db::check_duplicates(conn, config)?;
        let summary = format!(
            "config differs from the one applied to this database:\n{}",
            lines.join("\n")
        );
        if !yes && (json || !std::io::stdin().is_terminal()) {
            bail!("{summary}\nrerun with --yes to apply it");
        }
        // With `--json`, stderr holds nothing but a possible error document.
        if !json {
            eprintln!("{summary}");
        }
        if !yes {
            ensure!(confirm()?, "config not applied");
            agreed = Some(warnings);
        }
    }
    Ok(Change {
        hash,
        previous,
        schema,
        agreed,
    })
}

/// Apply an approved change, if there is one.
pub fn apply(conn: &mut Connection, config: &Config, change: &Change, actor: &str) -> Result<()> {
    let applied = change.previous.as_ref().map(|(hash, _)| hash);
    if applied != Some(&change.hash) || !db::indexes_current(conn, config)? {
        begin(conn, config, change, actor)?.commit()?;
    }
    Ok(())
}

/// Start a write transaction with the change applied in it, so that both are committed or neither.
pub fn begin<'a>(
    conn: &'a mut Connection,
    config: &Config,
    change: &Change,
    actor: &str,
) -> Result<Transaction<'a>> {
    // Prompting held no write lock, so verify that the answer still applies.
    let tx = conn.transaction()?;
    let current = applied(&tx)?;
    if current
        .as_ref()
        .is_some_and(|(current, _)| *current == change.hash)
    {
        if !db::indexes_current(&tx, config)? {
            db::sync_indexes(&tx, config)?;
        }
        return Ok(tx);
    }
    ensure!(
        current == change.previous,
        "config changed concurrently; rerun the command"
    );
    // A new constraint must be checked against every entity, so restore the tables first. The old
    // indexes go before that, as they may not allow what the history holds.
    if !db::complete(&tx)? {
        db::drop_indexes(&tx)?;
        db::rebuild(&tx)?;
    }
    if let Some(agreed) = &change.agreed {
        ensure!(
            *agreed == incompatible(config, &db::all(&tx)?),
            "entities changed while waiting for an answer; rerun the command to see the new warnings"
        );
    }
    db::append(
        &tx,
        actor,
        None,
        Payload::ConfigUpdated {
            hash: change.hash.clone(),
            schema: change.schema.clone(),
        },
    )?;
    db::sync_indexes(&tx, config)?;
    Ok(tx)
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

/// Every entity, folded from the history if the read tables are missing some.
fn entities(conn: &Connection) -> Result<Vec<Entity>> {
    // One snapshot, so that the check and the read agree.
    let tx = conn.unchecked_transaction()?;
    if db::complete(&tx)? {
        db::all(&tx)
    } else {
        Ok(fold(&db::events(&tx, None)?)?.into_values().collect())
    }
}

/// Warnings about existing entities that no longer fit the config.
fn incompatible(config: &Config, entities: &[Entity]) -> Vec<String> {
    let known: BTreeSet<&str> = entities.iter().map(|e| e.id.as_str()).collect();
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
                Some(definition) => {
                    if referenced(&definition.ty, value)
                        .iter()
                        .any(|id| !known.contains(id))
                    {
                        add(format!(
                            "field `{field}` of `{name}` refers to a missing entity"
                        ));
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    #[test]
    fn an_answer_does_not_cover_entities_that_appeared_since() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        config::init(Some(&path), false).unwrap();
        let old = config::load(Some(&path)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("[low, med, high]", "[low, med]")).unwrap();
        let new = config::load(Some(&path)).unwrap();

        let mut conn = db::open(&dir.path().join("tracker.db")).unwrap();
        sync(&mut conn, &old, "tester", false, false).unwrap();
        let mut change = check(&conn, &new, true, false).unwrap();
        // As if the user was asked while there were no entities.
        change.agreed = Some(Vec::new());

        let tx = write(&mut conn, &change.previous.as_ref().unwrap().0).unwrap();
        let created = Payload::EntityCreated {
            type_name: "ticket".into(),
            title: "t".into(),
            fields: [("priority".to_string(), json!("high"))]
                .into_iter()
                .collect(),
            body: String::new(),
            state: None,
        };
        db::append(&tx, "tester", Some("T-1"), created).unwrap();
        tx.commit().unwrap();

        let err = begin(&mut conn, &new, &change, "tester").unwrap_err();
        assert!(err.to_string().contains("entities changed"), "{err}");
    }
}
