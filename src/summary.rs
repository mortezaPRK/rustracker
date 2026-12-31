//! Counts by state over one or more databases, without writing to any of them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{Value, json};

use crate::cli::SummaryArgs;
use crate::config::{Config, state_matches};
use crate::{db, emit, schema};

#[derive(Serialize)]
struct Item {
    id: String,
    #[serde(rename = "type")]
    type_name: String,
    title: String,
    state: String,
}

#[derive(Default, Serialize)]
struct Summary {
    total: u64,
    counts: BTreeMap<String, u64>,
    /// Entities without a state.
    stateless: u64,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    groups: BTreeMap<String, Vec<Item>>,
}

#[derive(Serialize)]
struct Database {
    db: PathBuf,
    #[serde(flatten)]
    summary: Summary,
}

pub fn run(config: &Config, dbs: Vec<PathBuf>, args: SummaryArgs, json: bool) -> Result<()> {
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, patterns) in args.groups {
        groups.entry(name).or_default().extend(patterns);
    }

    let many = dbs.len() > 1 || !args.db_globs.is_empty();
    let mut paths: BTreeSet<PathBuf> = dbs.into_iter().collect();
    for pattern in &args.db_globs {
        let found = glob::glob(pattern).with_context(|| format!("invalid --db-glob {pattern}"))?;
        for path in found {
            paths.insert(path?);
        }
    }
    if paths.is_empty() && !many {
        let path = config.db.clone();
        paths.insert(path.context("no database: set `db` in the config or pass --db")?);
    }
    ensure!(!paths.is_empty(), "no database matches --db-glob");
    // One file may be named in several ways. A missing one is reported when it is opened.
    let mut seen = BTreeSet::new();
    paths.retain(|path| seen.insert(path.canonicalize().unwrap_or_else(|_| path.clone())));

    let type_name = args.type_name.as_deref();
    let mut known_type = type_name.is_none();
    let databases = paths
        .into_iter()
        .map(|path| {
            let (summary, known) = summarize(&path, type_name, &groups)
                .with_context(|| format!("cannot summarize {}", path.display()))?;
            known_type |= known;
            Ok(Database { db: path, summary })
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(name) = type_name {
        ensure!(known_type, "no database has a type `{name}`");
    }

    if !many {
        let database = &databases[0];
        return emit(json, database, || text(&database.summary));
    }
    let mut total = Summary::default();
    for Database { summary, .. } in &databases {
        total.total += summary.total;
        total.stateless += summary.stateless;
        for (state, n) in &summary.counts {
            *total.counts.entry(state.clone()).or_default() += n;
        }
    }
    let value = json!({
        "total": total.total,
        "counts": total.counts,
        "stateless": total.stateless,
        "databases": databases,
    });
    emit(json, &value, || {
        let mut out = text(&total);
        for Database { db, summary } in &databases {
            out += &format!("\n\n{}\n{}", db.display(), text(summary));
        }
        out
    })
}

/// Also returns whether the database knows the type.
fn summarize(
    path: &Path,
    type_name: Option<&str>,
    groups: &BTreeMap<String, Vec<String>>,
) -> Result<(Summary, bool)> {
    let mut conn = db::open_read_only(path)?;
    // One snapshot, so that the counts and the groups agree.
    let tx = conn.transaction()?;
    let mut summary = Summary {
        groups: groups
            .keys()
            .map(|name| (name.clone(), Vec::new()))
            .collect(),
        ..Summary::default()
    };
    // The database's own config, which may differ from the caller's.
    let types = schema::applied(&tx)?.map_or(Value::Null, |(_, mut s)| s["types"].take());
    count(&types, &tx, type_name, &mut summary)?;
    if !groups.is_empty() {
        collect(&types, &tx, type_name, groups, &mut summary)?;
    }
    let known = summary.total > 0 || type_name.is_some_and(|name| types.get(name).is_some());
    Ok((summary, known))
}

/// A type that no longer has a workflow has no state, whatever its history says.
fn has_states(types: &Value, type_name: &str) -> bool {
    types
        .get(type_name)
        .is_none_or(|t| !t["workflow"].is_null())
}

fn count(
    types: &Value,
    conn: &Connection,
    type_name: Option<&str>,
    summary: &mut Summary,
) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT type, state, count(*) FROM entities WHERE ?1 IS NULL OR type = ?1
         GROUP BY type, state",
    )?;
    let mut rows = stmt.query([type_name])?;
    while let Some(row) = rows.next()? {
        let (name, state): (String, Option<String>) = (row.get(0)?, row.get(1)?);
        let n = row.get::<_, i64>(2)? as u64;
        summary.total += n;
        match state.filter(|_| has_states(types, &name)) {
            Some(state) => *summary.counts.entry(state).or_default() += n,
            None => summary.stateless += n,
        }
    }
    Ok(())
}

fn collect(
    types: &Value,
    conn: &Connection,
    type_name: Option<&str>,
    groups: &BTreeMap<String, Vec<String>>,
    summary: &mut Summary,
) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, type, title, state FROM entities
         WHERE (?1 IS NULL OR type = ?1) AND state IS NOT NULL
         ORDER BY created_at, length(id), id",
    )?;
    let mut rows = stmt.query([type_name])?;
    while let Some(row) = rows.next()? {
        let (id, name, title, state): (String, String, String, String) =
            (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
        if !has_states(types, &name) {
            continue;
        }
        for (group, patterns) in groups {
            if patterns.iter().any(|p| matches(p, &state)) {
                summary.groups.entry(group.clone()).or_default().push(Item {
                    id: id.clone(),
                    type_name: name.clone(),
                    title: title.clone(),
                    state: state.clone(),
                });
            }
        }
    }
    Ok(())
}

/// Like `--state`, plus `*/sub` for a substate of any state.
fn matches(pattern: &str, state: &str) -> bool {
    match pattern.strip_prefix("*/").filter(|sub| *sub != "*") {
        Some(sub) => state.split_once('/').is_some_and(|(_, s)| s == sub),
        None => state_matches(pattern, state),
    }
}

fn text(summary: &Summary) -> String {
    let mut lines = vec![format!("total: {}", summary.total)];
    for (state, n) in &summary.counts {
        lines.push(format!("{state}: {n}"));
    }
    if summary.stateless > 0 {
        lines.push(format!("(no state): {}", summary.stateless));
    }
    for (name, items) in &summary.groups {
        lines.push(format!("{name}:"));
        for item in items {
            lines.push(format!("  {} [{}] {}", item.id, item.state, item.title));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_patterns() {
        assert!(matches("*/blocked", "ready/blocked"));
        assert!(!matches("*/blocked", "blocked"));
        assert!(matches("ready/*", "ready/blocked"));
        assert!(matches("done", "done"));
        assert!(!matches("done", "ready/done"));
    }
}
