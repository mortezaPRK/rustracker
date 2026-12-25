use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use rusqlite::types::Value as Sql;
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Row, Transaction, TransactionBehavior, params,
    params_from_iter,
};
use serde_json::{Value, json};
use ulid::Ulid;

use crate::config::Config;
use crate::event::{Entity, Event, Payload, apply, fold};
use crate::search;

const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    entity_id TEXT,
    kind TEXT NOT NULL,
    actor TEXT NOT NULL,
    ts TEXT NOT NULL,
    payload TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS events_entity ON events(entity_id);
CREATE INDEX IF NOT EXISTS events_kind ON events(kind);
-- One entry per entity: compaction replaces its creation with a snapshot.
CREATE INDEX IF NOT EXISTS events_created ON events(entity_id)
    WHERE kind IN ('entity_created', 'snapshot');
CREATE TABLE IF NOT EXISTS entities (
    id TEXT PRIMARY KEY,
    type TEXT NOT NULL,
    title TEXT NOT NULL,
    state TEXT,
    fields TEXT NOT NULL,
    body TEXT NOT NULL,
    embed INTEGER,
    created_at TEXT NOT NULL,
    comments TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS links (
    src TEXT NOT NULL,
    rel TEXT NOT NULL,
    dst TEXT NOT NULL,
    PRIMARY KEY (src, rel, dst)
);
CREATE INDEX IF NOT EXISTS links_dst ON links(dst);
";

pub fn open(path: &Path) -> Result<Connection> {
    let at = || format!("cannot open database {}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(at)?;
    }
    let mut conn = Connection::open(path).with_context(at)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    enable_wal(&conn).with_context(at)?;
    conn.set_transaction_behavior(TransactionBehavior::Immediate);
    conn.execute_batch(SCHEMA).with_context(at)?;
    conn.execute_batch(search::SCHEMA).with_context(at)?;
    search::migrate(&mut conn).with_context(at)?;
    Ok(conn)
}

/// SQLite skips the busy timeout when switching to WAL, so processes that open a new
/// database at the same time have to retry.
fn enable_wal(conn: &Connection) -> rusqlite::Result<()> {
    let start = Instant::now();
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(e)
                if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && start.elapsed() < BUSY_TIMEOUT =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// Append an event and project it into the read tables. Returns its seq.
pub fn append(
    tx: &Transaction,
    actor: &str,
    entity_id: Option<&str>,
    payload: Payload,
) -> Result<i64> {
    let mut event = Event {
        seq: 0,
        event_id: Ulid::generate().to_string(),
        entity_id: entity_id.map(String::from),
        actor: actor.to_string(),
        ts: format!("{:.3}", Timestamp::now()),
        payload,
    };
    event.seq = insert_event(tx, None, &event)?;
    if let Some(id) = entity_id {
        save(tx, &apply(find(tx, id)?, &event)?)?;
    }
    Ok(event.seq)
}

/// Store an event without projecting it. `seq` overrides the next free number, so that
/// compaction can put a snapshot in the place of the events it folded.
pub fn insert_event(tx: &Transaction, seq: Option<i64>, event: &Event) -> Result<i64> {
    let payload = serde_json::to_value(&event.payload)?;
    tx.execute(
        "INSERT INTO events (seq, event_id, entity_id, kind, actor, ts, payload)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            seq,
            event.event_id,
            event.entity_id,
            payload["kind"].as_str(),
            event.actor,
            event.ts,
            payload["payload"].to_string(),
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

/// Events in order, for one entity or for the whole database.
pub fn events(conn: &Connection, entity_id: Option<&str>) -> Result<Vec<Event>> {
    // One query with `?1 IS NULL OR entity_id = ?1` could not use the index.
    let filter = match entity_id {
        Some(_) => "entity_id = ?1",
        None => "?1 IS NULL",
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT seq, event_id, entity_id, actor, ts, kind, payload FROM events
         WHERE {filter} ORDER BY seq"
    ))?;
    let mut rows = stmt.query([entity_id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let seq = row.get(0)?;
        let (kind, payload): (String, String) = (row.get(5)?, row.get(6)?);
        let mut payload =
            parse_payload(&kind, &payload).with_context(|| format!("cannot read event {seq}"))?;
        // Snapshots written before entities had versions hold none.
        if let Payload::Snapshot(entity) = &mut payload {
            entity.version = seq;
        }
        out.push(Event {
            seq,
            event_id: row.get(1)?,
            entity_id: row.get(2)?,
            actor: row.get(3)?,
            ts: row.get(4)?,
            payload,
        });
    }
    Ok(out)
}

pub fn parse_payload(kind: &str, payload: &str) -> Result<Payload> {
    let payload: Value = serde_json::from_str(payload)?;
    Ok(serde_json::from_value(
        json!({ "kind": kind, "payload": payload }),
    )?)
}

/// Next free ID for a prefix. Call it in the transaction that creates the entity.
/// Entities are never deleted, so the highest number in the history is the counter. The read
/// tables may be incomplete.
pub fn next_id(tx: &Transaction, prefix: &str) -> Result<String> {
    let start = format!("{prefix}-");
    let n: i64 = tx.query_row(
        // '.' follows '-', so the range is every ID that starts with the prefix.
        "SELECT COALESCE(MAX(CAST(substr(entity_id, length(?1) + 1) AS INTEGER)), 0) + 1
         FROM events INDEXED BY events_created
         WHERE kind IN ('entity_created', 'snapshot') AND entity_id >= ?1 AND entity_id < ?2
         AND instr(substr(entity_id, length(?1) + 1), '-') = 0",
        [&start, &format!("{prefix}.")],
        |row| row.get(0),
    )?;
    Ok(format!("{start}{n}"))
}

const SELECT: &str = "SELECT id, type, title, state, fields, body, embed, created_at, comments,
    (SELECT json_group_array(json_object('rel', rel, 'dst', dst)) FROM links WHERE src = id),
    (SELECT MAX(seq) FROM events WHERE entity_id = id)
    FROM entities";

fn entity(row: &Row) -> Result<Entity> {
    let text = |i| row.get::<_, String>(i);
    Ok(Entity {
        id: row.get(0)?,
        type_name: row.get(1)?,
        title: row.get(2)?,
        state: row.get(3)?,
        fields: serde_json::from_str(&text(4)?)?,
        body: row.get(5)?,
        embed: row.get(6)?,
        created_at: row.get(7)?,
        comments: serde_json::from_str(&text(8)?)?,
        links: serde_json::from_str(&text(9)?)?,
        version: row.get(10)?,
    })
}

pub fn find(conn: &Connection, id: &str) -> Result<Option<Entity>> {
    conn.prepare_cached(&format!("{SELECT} WHERE id = ?1"))?
        .query_row([id], |row| Ok(entity(row)))
        .optional()?
        .transpose()
}

pub fn load(conn: &Connection, id: &str) -> Result<Entity> {
    find(conn, id)?.with_context(|| format!("no entity `{id}`"))
}

/// Every entity, oldest first.
pub fn all(conn: &Connection) -> Result<Vec<Entity>> {
    matching(conn, None, None, &[])
}

/// A value to look up in an indexed field.
pub struct FieldFilter<'a> {
    pub name: &'a str,
    pub value: Value,
    /// Also match entities without a value, because the value is the field's default.
    pub or_unset: bool,
}

/// Every entity of this type and state (`ready` includes `ready/*`), oldest first. Filtering here
/// saves reading and parsing the others.
///
/// `fields` are indexed fields of `type_name`.
pub fn matching(
    conn: &Connection,
    type_name: Option<&str>,
    state: Option<&str>,
    fields: &[FieldFilter],
) -> Result<Vec<Entity>> {
    let state = state.map(|s| s.strip_suffix("/*").unwrap_or(s));
    let mut conditions = vec![
        "(?1 IS NULL OR state = ?1 OR substr(state, 1, length(?1) + 1) = ?1 || '/')".to_string(),
    ];
    let mut values = vec![state.map_or(Sql::Null, |s| Sql::Text(s.to_string()))];
    // SQLite only uses a partial index if the query repeats its condition literally.
    if let Some(name) = type_name {
        conditions.push(format!("type = {}", quote(name)));
    }
    for field in fields {
        let condition = field_condition(field.name, values.len() + 1);
        conditions.push(match type_name {
            Some(type_name) if field.or_unset => or_unset(type_name, field.name, &condition),
            _ => condition,
        });
        let value = &field.value;
        values.extend([Sql::Text(sql_kind(value).to_string()), sql_value(value)]);
    }
    conn.prepare(&format!(
        "{SELECT} WHERE {} ORDER BY created_at, length(id), id",
        conditions.join(" AND ")
    ))?
    .query_map(params_from_iter(values), |row| Ok(entity(row)))?
    .map(|e| e?)
    .collect()
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The JSON path of a field as an SQL literal. The label is escaped as in the stored JSON.
fn field_path(name: &str) -> String {
    quote(&format!("$.{}", Value::from(name)))
}

/// The two indexed expressions. The kind keeps apart values that `json_extract` alone would
/// not, such as `true` and `1` left behind by a change of the field's type.
fn field_exprs(name: &str) -> (String, String) {
    column_exprs("fields", name)
}

/// The same for another row's fields, such as `NEW.fields` in a trigger.
fn column_exprs(column: &str, name: &str) -> (String, String) {
    let path = field_path(name);
    let kind = format!(
        "CASE json_type({column}, {path}) WHEN 'integer' THEN 'number' WHEN 'real' THEN 'number' \
         WHEN 'true' THEN 'bool' WHEN 'false' THEN 'bool' ELSE json_type({column}, {path}) END"
    );
    (kind, format!("json_extract({column}, {path})"))
}

fn sql_kind(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        _ => "text",
    }
}

/// Matches a field against the parameters `?first` (kind) and the one after it (value).
fn field_condition(name: &str, first: usize) -> String {
    let (kind, value) = field_exprs(name);
    format!("{kind} = ?{first} AND {value} = ?{}", first + 1)
}

/// Also match rows without a value. An `OR` would scan the type, so this is two index lookups.
fn or_unset(type_name: &str, name: &str, condition: &str) -> String {
    let (kind, value) = field_exprs(name);
    let rows = format!(
        "SELECT id FROM entities WHERE type = {} AND",
        quote(type_name)
    );
    format!("id IN ({rows} {condition} UNION ALL {rows} {kind} IS NULL AND {value} IS NULL)")
}

/// How `json_extract` returns a stored value.
fn sql_value(value: &Value) -> Sql {
    match value {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Integer((*b).into()),
        Value::Number(n) => match n.as_i64() {
            Some(n) => Sql::Integer(n),
            None => n.as_f64().map_or(Sql::Null, Sql::Real),
        },
        Value::String(s) => Sql::Text(s.clone()),
        value => Sql::Text(value.to_string()),
    }
}

/// The entity of this type that has this value in a unique field.
pub fn holder(
    conn: &Connection,
    type_name: &str,
    field: &str,
    value: &Value,
) -> Result<Option<String>> {
    let sql = format!(
        "SELECT id FROM entities WHERE type = {} AND {}",
        quote(type_name),
        field_condition(field, 1)
    );
    Ok(conn
        .query_row(&sql, params![sql_kind(value), sql_value(value)], |row| {
            row.get(0)
        })
        .optional()?)
}

/// Values that break a `unique` field, compared the way its index compares them.
pub fn duplicates(conn: &Connection, config: &Config) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for (type_name, ty) in &config.types {
        for (name, _) in ty.fields.iter().filter(|(_, f)| f.unique) {
            let (kind, value) = field_exprs(name);
            let mut stmt = conn.prepare(&format!(
                "SELECT min(fields -> {}), group_concat(id, ', ' ORDER BY length(id), id)
                 FROM entities WHERE type = {} AND {value} IS NOT NULL
                 GROUP BY {kind}, {value} HAVING count(*) > 1",
                field_path(name),
                quote(type_name)
            ))?;
            let rows = stmt.query_map([], |row| {
                let (value, ids): (String, String) = (row.get(0)?, row.get(1)?);
                Ok(format!("  `{name}` of `{type_name}` is {value} in {ids}"))
            })?;
            for row in rows {
                out.push(row?);
            }
        }
    }
    Ok(out)
}

/// Fails if existing values break a `unique` field.
pub fn check_duplicates(conn: &Connection, config: &Config) -> Result<()> {
    let duplicates = duplicates(conn, config)?;
    ensure!(
        duplicates.is_empty(),
        "config cannot be applied, existing values are not unique:\n{}\n\
         revert the config, change those values, then apply it again",
        duplicates.join("\n")
    );
    Ok(())
}

/// One index or trigger that the config asks for.
struct FieldObject {
    name: String,
    sql: String,
    /// Where in the config it comes from.
    at: String,
}

/// The field indexes, and for each unique one the triggers that guard it. An older `rt` saves
/// entities with `INSERT OR REPLACE`, which a unique index alone turns into deleting the other one.
fn field_objects(config: &Config) -> Vec<FieldObject> {
    let indexed = config.types.iter().flat_map(|(type_name, ty)| {
        let fields = ty.fields.iter().filter(|(_, f)| f.unique || f.index);
        fields.map(move |(name, field)| (type_name, name, field))
    });
    let mut out = Vec::new();
    // Numbered, because SQLite ignores case in names and `area` and `Area` are two fields.
    for (i, (type_name, name, field)) in indexed.enumerate() {
        let at = format!("types.{type_name}.fields.{name}");
        let type_value = quote(type_name);
        let (kind, value) = field_exprs(name);
        let unique = if field.unique { "UNIQUE " } else { "" };
        let index = format!("field:{i}");
        out.push(FieldObject {
            sql: format!(
                "CREATE {unique}INDEX \"{index}\" ON entities({kind}, {value}) \
                 WHERE type = {type_value}"
            ),
            name: index,
            at: at.clone(),
        });
        if !field.unique {
            continue;
        }
        let (new_kind, new_value) = column_exprs("NEW.fields", name);
        // An SQL literal cannot hold a NUL.
        let message = format!("field `{name}` of `{type_name}` must be unique");
        let message = quote(&message.replace('\0', "\\0"));
        for event in ["INSERT", "UPDATE"] {
            let trigger = format!("unique:{i}:{}", event.to_lowercase());
            out.push(FieldObject {
                sql: format!(
                    "CREATE TRIGGER \"{trigger}\" BEFORE {event} ON entities \
                     WHEN NEW.type = {type_value} AND EXISTS (SELECT 1 FROM entities \
                     WHERE type = {type_value} AND {kind} = {new_kind} \
                     AND {value} = {new_value} AND id <> NEW.id) \
                     BEGIN SELECT RAISE(ABORT, {message}); END"
                ),
                name: trigger,
                at: at.clone(),
            });
        }
    }
    out
}

/// `(type, name, sql)` of the field indexes and triggers in the database.
fn installed(conn: &Connection) -> Result<Vec<(String, String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT type, name, sql FROM sqlite_schema
         WHERE type IN ('index', 'trigger') AND (name GLOB 'field:*' OR name GLOB 'unique:*')",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Whether the database has exactly the indexes and triggers the config asks for. An older `rt`
/// changes the applied schema without touching them.
pub fn indexes_current(conn: &Connection, config: &Config) -> Result<bool> {
    let have: BTreeSet<_> = installed(conn)?
        .into_iter()
        .map(|(_, _, sql)| sql)
        .collect();
    let want: BTreeSet<_> = field_objects(config).into_iter().map(|o| o.sql).collect();
    Ok(have == want)
}

pub fn drop_indexes(tx: &Transaction) -> Result<()> {
    for (kind, name, _) in installed(tx)? {
        tx.execute_batch(&format!("DROP {kind} \"{}\"", name.replace('"', "\"\"")))?;
    }
    Ok(())
}

/// Make the field indexes and triggers match the config.
pub fn sync_indexes(tx: &Transaction, config: &Config) -> Result<()> {
    check_duplicates(tx, config)?;
    drop_indexes(tx)?;
    for object in field_objects(config) {
        tx.execute_batch(&object.sql)
            .with_context(|| format!("cannot create {} for {}", object.name, object.at))?;
    }
    Ok(())
}

/// `(rel, src)` of every link pointing at `id`. Outgoing links are in `Entity::links`.
pub fn incoming(conn: &Connection, id: &str) -> Result<Vec<(String, String)>> {
    let mut stmt =
        conn.prepare_cached("SELECT rel, src FROM links WHERE dst = ?1 ORDER BY rel, src")?;
    let rows = stmt.query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn save(tx: &Transaction, e: &Entity) -> Result<()> {
    tx.prepare_cached(
        // Not `OR REPLACE`: that would delete another entity holding the same unique value.
        "INSERT INTO entities
         (id, type, title, state, fields, body, embed, created_at, comments)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (id) DO UPDATE SET
         type = excluded.type, title = excluded.title, state = excluded.state,
         fields = excluded.fields, body = excluded.body, embed = excluded.embed,
         created_at = excluded.created_at, comments = excluded.comments",
    )?
    .execute(params![
        e.id,
        e.type_name,
        e.title,
        e.state,
        serde_json::to_string(&e.fields)?,
        e.body,
        e.embed,
        e.created_at,
        serde_json::to_string(&e.comments)?,
    ])?;
    tx.prepare_cached("DELETE FROM links WHERE src = ?1")?
        .execute([&e.id])?;
    for link in &e.links {
        tx.prepare_cached("INSERT INTO links (src, rel, dst) VALUES (?1, ?2, ?3)")?
            .execute([&e.id, &link.rel, &link.dst])?;
    }
    search::index(tx, e)
}

/// Whether the read tables have a row for every entity in the history.
pub fn complete(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT (SELECT COUNT(*) FROM events WHERE kind IN ('entity_created', 'snapshot'))
             <= (SELECT COUNT(*) FROM entities)",
        [],
        |row| row.get(0),
    )?)
}

/// Recreate the read tables from events. Returns the number of events and entities.
pub fn rebuild(tx: &Transaction) -> Result<(usize, usize)> {
    tx.execute_batch("DELETE FROM entities; DELETE FROM links;")?;
    search::clear(tx)?;
    let events = events(tx, None)?;
    let entities = fold(&events)?;
    for entity in entities.values() {
        save(tx, entity)?;
    }
    Ok((events.len(), entities.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_lookups_use_the_index() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        let (kind, value) = field_exprs("area");
        conn.execute_batch(&format!(
            "CREATE INDEX by_area ON entities({kind}, {value}) WHERE type = 'rfc'"
        ))
        .unwrap();
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT id FROM entities WHERE type = 'rfc' AND {}",
            field_condition("area", 1)
        );
        let plan: String = conn
            .query_row(&sql, ["text", "cli"], |row| row.get(3))
            .unwrap();
        assert!(plan.contains("by_area"), "{plan}");

        // Matching a default also finds the rows without a value, still through the index.
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT id FROM entities WHERE type = 'rfc' AND {}",
            or_unset("rfc", "area", &field_condition("area", 1))
        );
        let mut stmt = conn.prepare(&sql).unwrap();
        let plan: Vec<String> = stmt
            .query_map(["text", "cli"], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let searches = plan
            .iter()
            .filter(|step| step.contains("by_area (<expr>=?"));
        assert_eq!(searches.count(), 2, "{plan:?}");
    }
}
