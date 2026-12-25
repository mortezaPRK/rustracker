//! `log`, `diff` and `compact`: everything that reads or folds the event history.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use rusqlite::TransactionBehavior;
use serde_json::{Map, Value, json};
use similar::TextDiff;
use ulid::Ulid;

use crate::cli::{CompactArgs, DiffArgs, LogArgs};
use crate::event::{Entity, Event, Link, Payload, fold};
use crate::{Ctx, db, emit};

pub fn log(ctx: &mut Ctx, args: LogArgs) -> Result<()> {
    let events = db::events(&ctx.conn, args.id.as_deref())?;
    if let Some(id) = &args.id {
        ensure!(!events.is_empty(), "no entity `{id}`");
    }
    emit(ctx.json, &events, || {
        events.iter().map(line).collect::<Vec<_>>().join("\n")
    })
}

/// Keep free text on the line it is written on.
fn short(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

fn line(event: &Event) -> String {
    let detail = match &event.payload {
        Payload::ConfigUpdated { hash, .. } => format!("config_updated {hash:.12}"),
        Payload::EntityCreated {
            type_name, title, ..
        } => format!("entity_created {type_name}: {}", short(title)),
        Payload::FieldsPatched { fields } => {
            let fields: Vec<_> = fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
            format!("fields_patched {}", fields.join(" "))
        }
        Payload::TitleUpdated { title } => format!("title_updated {}", short(title)),
        Payload::BodyUpdated { body } => format!("body_updated ({} lines)", body.lines().count()),
        Payload::StateTransitioned { from, to } => format!(
            "state_transitioned {} -> {to}",
            from.as_deref().unwrap_or("(none)")
        ),
        Payload::LinkAdded(link) => format!("link_added {} {}", link.rel, link.dst),
        Payload::LinkRemoved(link) => format!("link_removed {} {}", link.rel, link.dst),
        Payload::CommentAdded { text } => format!("comment_added {}", short(text)),
        Payload::EmbedSet { embed } => format!("embed_set {embed}"),
        Payload::Snapshot(entity) => format!(
            "snapshot (earlier history compacted) {}: {}",
            entity.type_name,
            short(&entity.title)
        ),
    };
    format!(
        "{} {} {} {} {detail}",
        event.seq,
        event.ts,
        short(&event.actor),
        event.entity_id.as_deref().unwrap_or("-"),
    )
}

/// The entity right after event `seq`, given all of its events.
fn state_at(events: &[Event], id: &str, seq: i64) -> Result<Entity> {
    let first = events
        .first()
        .with_context(|| format!("no entity `{id}`"))?;
    if seq < first.seq {
        if matches!(first.payload, Payload::Snapshot(_)) {
            bail!(
                "history of {id} before seq {0} was compacted, so its state at seq {seq} is unknown; use seq {0} or later",
                first.seq
            );
        }
        bail!(
            "{id} did not exist at seq {seq}; it was created at seq {}",
            first.seq
        );
    }
    fold(events.iter().take_while(|e| e.seq <= seq))?
        .remove(id)
        .with_context(|| format!("no entity `{id}`"))
}

/// The values that can change, by name.
fn values(entity: &Entity) -> BTreeMap<String, Value> {
    let mut values = BTreeMap::from([
        ("title".to_string(), json!(entity.title)),
        ("state".to_string(), json!(entity.state)),
        ("embed".to_string(), json!(entity.embed)),
    ]);
    for (key, value) in &entity.fields {
        values.insert(format!("fields.{key}"), value.clone());
    }
    values
}

pub fn diff(ctx: &mut Ctx, args: DiffArgs) -> Result<()> {
    let DiffArgs { id, seq1, seq2 } = args;
    // Deferred, so that the latest seq and the events are from the same moment.
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Deferred)?;
    let latest: i64 = tx.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |row| {
        row.get(0)
    })?;
    for seq in [seq1, seq2] {
        ensure!(
            seq <= latest,
            "there is no seq {seq} yet; the latest is {latest}"
        );
    }
    let events = db::events(&tx, Some(&id))?;
    drop(tx);
    let old = state_at(&events, &id, seq1)?;
    let new = state_at(&events, &id, seq2)?;
    let mut text = vec![format!("{id} seq {seq1} -> {seq2}")];

    let (a, b) = (values(&old), values(&new));
    let mut changes = Map::new();
    for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
        let (from, to) = (a.get(key), b.get(key));
        if from != to {
            let show = |v: Option<&Value>| match v {
                None | Some(Value::Null) => "(unset)".to_string(),
                Some(v) => v.to_string(),
            };
            text.push(format!("{key}: {} -> {}", show(from), show(to)));
            changes.insert(key.clone(), json!({ "old": from, "new": to }));
        }
    }

    let links_added: Vec<&Link> = new.links.difference(&old.links).collect();
    let links_removed: Vec<&Link> = old.links.difference(&new.links).collect();
    for (sign, links) in [('-', &links_removed), ('+', &links_added)] {
        for link in links {
            text.push(format!("{sign} link {} {}", link.rel, link.dst));
        }
    }

    // Comments are only ever appended, so one list is a prefix of the other.
    let common = old.comments.len().min(new.comments.len());
    let (removed, added) = (&old.comments[common..], &new.comments[common..]);
    for (sign, comments) in [('-', removed), ('+', added)] {
        for c in comments {
            // Indented, so that no line of it reads as another change.
            let body = c.text.replace("\r\n", "\n").replace(['\r', '\n'], "\n    ");
            text.push(format!("{sign} comment {}: {body}", short(&c.actor)));
        }
    }

    let body = (old.body != new.body).then(|| {
        TextDiff::from_lines(&old.body, &new.body)
            .unified_diff()
            .header(&format!("body@{seq1}"), &format!("body@{seq2}"))
            .to_string()
    });
    text.extend(body.clone());
    if text.len() == 1 {
        text.push("no changes".to_string());
    }

    let value = json!({
        "id": id,
        "seq1": seq1,
        "seq2": seq2,
        "changes": changes,
        "links": { "added": links_added, "removed": links_removed },
        "comments": { "added": added, "removed": removed },
        "body": body,
    });
    emit(ctx.json, &value, || text.join("\n"))
}

/// The first seq that `--before` leaves alone.
fn cutoff(events: &[Event], before: &str) -> Result<i64> {
    if let Ok(seq) = before.parse() {
        return Ok(seq);
    }
    // A bare date means midnight UTC.
    let time = before
        .parse::<Timestamp>()
        .or_else(|_| format!("{before}T00:00:00Z").parse())
        .with_context(|| {
            format!("invalid --before `{before}`: expected a seq, YYYY-MM-DD or an RFC 3339 time")
        })?;
    // Stop at the first newer event, even if the clock later went backwards.
    for event in events {
        if event.ts.parse::<Timestamp>()? >= time {
            return Ok(event.seq);
        }
    }
    Ok(i64::MAX)
}

pub fn compact(ctx: &mut Ctx, args: CompactArgs) -> Result<()> {
    let tx = ctx.conn.transaction()?;
    let events = db::events(&tx, None)?;
    let cutoff = match &args.before {
        Some(before) => cutoff(&events, before)?,
        None => i64::MAX,
    };
    let state = fold(&events)?;

    let mut entities: BTreeMap<&str, Vec<&Event>> = BTreeMap::new();
    let mut configs = Vec::new();
    for event in events.iter().filter(|e| e.seq < cutoff) {
        match &event.entity_id {
            Some(id) => entities.entry(id).or_default().push(event),
            None => configs.push(event),
        }
    }
    // The latest config stays.
    configs.pop();

    let mut delete = tx.prepare("DELETE FROM events WHERE seq = ?1")?;
    for event in &configs {
        delete.execute([event.seq])?;
    }
    let (mut folded, mut snapshots) = (0, 0);
    for (id, history) in entities {
        // A single event is already as compact as it gets.
        let [_, .., last] = history[..] else {
            continue;
        };
        let entity = fold(history.iter().copied())?
            .remove(id)
            .with_context(|| format!("no entity `{id}`"))?;
        for event in &history {
            delete.execute([event.seq])?;
        }
        let snapshot = Event {
            event_id: Ulid::generate().to_string(),
            payload: Payload::Snapshot(entity),
            ..last.clone()
        };
        db::insert_event(&tx, Some(last.seq), &snapshot)?;
        folded += history.len();
        snapshots += 1;
    }
    drop(delete);

    ensure!(
        fold(&db::events(&tx, None)?)? == state,
        "compaction would change the current state; nothing was changed"
    );
    tx.commit()?;

    // A reader can keep the write-ahead log from being truncated, which the pragma only reports
    // in its result.
    let mut pending = false;
    if args.vacuum {
        pending = ctx
            .conn
            .execute_batch("VACUUM;")
            .and_then(|()| {
                ctx.conn
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
            })
            .context("history was compacted, but the database could not be vacuumed")?;
    }

    let mut value = json!({
        "folded_events": folded,
        "snapshots": snapshots,
        "removed_config_events": configs.len(),
    });
    if pending {
        value["vacuum_pending"] = true.into();
    }
    emit(ctx.json, &value, || {
        let mut text = format!(
            "folded {folded} events into {snapshots} snapshots, removed {} old config events",
            configs.len()
        );
        if pending {
            text += "\ndisk space is not reclaimed yet, because the database is in use; \
                     run `rt compact --vacuum` again later";
        }
        text
    })
}
