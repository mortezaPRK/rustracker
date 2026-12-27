use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::cli::{IdArgs, SearchArgs, SearchMode};
use crate::config::{Config, Embeddings};
use crate::event::{Comment, Entity, Payload};
use crate::{Ctx, db, emit, schema};

/// Search tables, created on every open (use `IF NOT EXISTS`).
/// `vectors` is keyed by content rather than entity, so it survives `rt rebuild` and only
/// changed chunks have to be embedded again.
pub const SCHEMA: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(id UNINDEXED, title, body, fields, comments);
CREATE TABLE IF NOT EXISTS chunks (entity_id TEXT NOT NULL, hash TEXT NOT NULL, text TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS chunks_entity ON chunks(entity_id);
CREATE INDEX IF NOT EXISTS chunks_hash ON chunks(hash);
CREATE TABLE IF NOT EXISTS vectors (
    model TEXT NOT NULL,
    hash TEXT NOT NULL,
    vector BLOB NOT NULL,
    PRIMARY KEY (model, hash)
);
";

/// Upgrade older search tables: add `fts_rows` when missing, and recreate `fts` when it
/// predates the `comments` column.
pub fn migrate(conn: &mut Connection) -> Result<()> {
    let has_fts_rows = |c: &Connection| -> Result<bool> {
        Ok(
            c.prepare("SELECT 1 FROM sqlite_master WHERE name = 'fts_rows'")?
                .exists([])?,
        )
    };
    let has_comments = |c: &Connection| -> Result<bool> {
        Ok(
            c.prepare("SELECT 1 FROM pragma_table_info('fts') WHERE name = 'comments'")?
                .exists([])?,
        )
    };
    if has_fts_rows(conn)? && has_comments(conn)? {
        return Ok(());
    }
    let tx = conn.transaction()?;
    if !has_comments(&tx)? {
        tx.execute_batch(
            "DROP TABLE fts;
             CREATE VIRTUAL TABLE fts USING fts5(id UNINDEXED, title, body, fields, comments);
             CREATE TABLE IF NOT EXISTS fts_rows (row INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE);
             DELETE FROM fts_rows;",
        )?;
        let mut stmt = tx.prepare("SELECT id, title, body, fields, comments FROM entities")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let title: String = row.get(1)?;
            let body: String = row.get(2)?;
            let fields: Map<String, Value> = serde_json::from_str(&row.get::<_, String>(3)?)?;
            let comments: Vec<Comment> = serde_json::from_str(&row.get::<_, String>(4)?)?;
            index_fts(&tx, &id, &title, &body, &fields, &comments)?;
        }
    } else if !has_fts_rows(&tx)? {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS fts_rows (row INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE);
             INSERT OR IGNORE INTO fts_rows (row, id) SELECT rowid, id FROM fts;",
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Longest piece of a body embedded as one vector, in bytes.
const CHUNK: usize = 1500;
const TIMEOUT: Duration = Duration::from_secs(60);

/// A list's items as they are, not as JSON with its escapes.
fn scalar_texts(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| scalar_texts(item, out)),
        Value::String(text) => out.push(text.clone()),
        other => out.push(other.to_string()),
    }
}

fn index_fts(
    tx: &Transaction,
    id: &str,
    title: &str,
    body: &str,
    entity_fields: &Map<String, Value>,
    entity_comments: &[Comment],
) -> Result<()> {
    let mut fields = Vec::new();
    for value in entity_fields.values() {
        scalar_texts(value, &mut fields);
    }
    let comments: Vec<&str> = entity_comments.iter().map(|c| c.text.as_str()).collect();
    tx.prepare_cached("INSERT OR IGNORE INTO fts_rows (id) VALUES (?1)")?
        .execute([id])?;
    let row: i64 = tx
        .prepare_cached("SELECT row FROM fts_rows WHERE id = ?1")?
        .query_row([id], |row| row.get(0))?;
    tx.prepare_cached("DELETE FROM fts WHERE rowid = ?1")?
        .execute([row])?;
    tx.prepare_cached(
        "INSERT INTO fts (rowid, id, title, body, fields, comments) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        row,
        id,
        title,
        body,
        fields.join("\n"),
        comments.join("\n"),
    ])?;
    Ok(())
}

/// Called after every change to an entity, in the same transaction.
pub fn index(tx: &Transaction, entity: &Entity) -> Result<()> {
    index_fts(
        tx,
        &entity.id,
        &entity.title,
        &entity.body,
        &entity.fields,
        &entity.comments,
    )?;

    tx.prepare_cached("DELETE FROM chunks WHERE entity_id = ?1")?
        .execute([&entity.id])?;
    for piece in split(&entity.body) {
        let text = format!("{}\n\n{piece}", entity.title);
        let text = text.trim();
        let hash: String = Sha256::digest(text)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        tx.prepare_cached("INSERT INTO chunks (entity_id, hash, text) VALUES (?1, ?2, ?3)")?
            .execute([&entity.id, &hash, text])?;
    }
    Ok(())
}

/// Called by `rt rebuild` before every entity is indexed again.
pub fn clear(tx: &Transaction) -> Result<()> {
    tx.execute_batch("DELETE FROM fts; DELETE FROM fts_rows; DELETE FROM chunks;")?;
    Ok(())
}

#[derive(Serialize)]
struct Hit {
    id: String,
    #[serde(rename = "type")]
    type_name: String,
    title: String,
    state: Option<String>,
}

pub fn search(ctx: &mut Ctx, args: SearchArgs) -> Result<()> {
    let type_name = args.type_name.as_deref();
    if let Some(name) = type_name {
        ctx.config.entity_type(name)?;
    }
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Deferred)?;
    let vectors = || vector_search(&tx, &ctx.config, &args.query, type_name);
    let rankings = match args.mode {
        SearchMode::Fts => vec![full_text_search(&tx, &args.query, type_name)?],
        SearchMode::Vec => vec![
            vectors()?.context("no vectors to search: set `embeddings` and run `rt embed sync`")?,
        ],
        SearchMode::Hybrid => {
            let mut rankings = vec![full_text_search(&tx, &args.query, type_name)?];
            match vectors() {
                Ok(ranking) => rankings.extend(ranking),
                Err(e) => eprintln!("warning: full-text results only: {e:#}"),
            }
            rankings
        }
    };

    let mut hits = Vec::new();
    for id in fuse(rankings).into_iter().take(args.limit) {
        let mut e = db::load(&tx, &id)?;
        ctx.config.hide_stale_state(&mut e);
        hits.push(Hit {
            id,
            type_name: e.type_name,
            title: e.title,
            state: e.state,
        });
    }
    tx.commit()?;
    emit(ctx.json, &hits, || {
        if hits.is_empty() {
            return "no results".to_string();
        }
        let line = |h: &Hit| {
            let state = h
                .state
                .as_ref()
                .map_or(String::new(), |s| format!("[{s}] "));
            format!("{}  {state}{}", h.id, h.title)
        };
        hits.iter().map(line).collect::<Vec<_>>().join("\n")
    })
}

/// IDs matching every word of the query, best first.
fn full_text_search(
    conn: &Connection,
    query: &str,
    type_name: Option<&str>,
) -> Result<Vec<String>> {
    // Every word is quoted so that punctuation is never read as FTS5 syntax.
    let terms: Vec<String> = query
        .split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
        .collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT fts.id FROM fts JOIN entities e ON e.id = fts.id
         WHERE fts MATCH ?1 AND (?2 IS NULL OR e.type = ?2) ORDER BY rank, e.id",
    )?;
    let ids = stmt.query_map(params![terms.join(" "), type_name], |row| row.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// IDs ordered by their closest chunk, or `None` if there is nothing to compare with.
fn vector_search(
    conn: &Connection,
    config: &Config,
    query: &str,
    type_name: Option<&str>,
) -> Result<Option<Vec<String>>> {
    let Some(provider) = &config.embeddings else {
        return Ok(None);
    };
    let mut stmt = conn.prepare(
        "SELECT e.id, e.type, e.embed, v.vector FROM entities e
         JOIN chunks c ON c.entity_id = e.id
         JOIN vectors v ON v.hash = c.hash AND v.model = ?1
         WHERE ?2 IS NULL OR e.type = ?2",
    )?;
    let mut rows = stmt.query(params![model_key(provider), type_name])?;
    let mut chunks: Vec<(String, Vec<f32>)> = Vec::new();
    while let Some(row) = rows.next()? {
        if opted_in(config, &row.get::<_, String>(1)?, row.get(2)?) {
            let blob: Vec<u8> = row.get(3)?;
            let vector = blob.as_chunks().0.iter().map(|b| f32::from_le_bytes(*b));
            chunks.push((row.get(0)?, vector.collect()));
        }
    }
    if chunks.is_empty() {
        return Ok(None);
    }

    let target = embed(provider, query)?;
    let mut best = BTreeMap::new();
    for (id, vector) in chunks {
        ensure!(
            vector.len() == target.len(),
            "stored vectors have another size: change `embeddings.model` and run `rt embed sync`"
        );
        let score = cosine(&target, &vector);
        let entry = best.entry(id).or_insert(score);
        *entry = score.max(*entry);
    }
    Ok(Some(by_score(best)))
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
    let norm = (dot(a, a) * dot(b, b)).sqrt();
    if norm == 0.0 { 0.0 } else { dot(a, b) / norm }
}

/// Highest score first; ties stay in ID order.
fn by_score(scores: BTreeMap<String, f32>) -> Vec<String> {
    let mut scores: Vec<_> = scores.into_iter().collect();
    scores.sort_by(|a, b| b.1.total_cmp(&a.1));
    scores.into_iter().map(|(id, _)| id).collect()
}

/// Reciprocal rank fusion. A single ranking keeps its order.
fn fuse(rankings: Vec<Vec<String>>) -> Vec<String> {
    let mut scores = BTreeMap::new();
    for ranking in rankings {
        for (rank, id) in ranking.into_iter().enumerate() {
            *scores.entry(id).or_insert(0.0) += 1.0 / (61.0 + rank as f32);
        }
    }
    by_score(scores)
}

fn opted_in(config: &Config, type_name: &str, embed: Option<bool>) -> bool {
    embed.unwrap_or_else(|| config.types.get(type_name).is_some_and(|t| t.embed))
}

pub fn embed_sync(ctx: &mut Ctx) -> Result<()> {
    let provider = ctx
        .config
        .embeddings
        .as_ref()
        .context("no `embeddings` in the config")?;
    let model = model_key(provider);

    let tx = schema::write(&mut ctx.conn, &ctx.schema.hash)?;
    // Chunks that should have a vector; those that already do are removed below.
    let mut missing = BTreeMap::new();
    {
        let mut stmt = tx.prepare(
            "SELECT c.hash, c.text, e.type, e.embed FROM chunks c
             JOIN entities e ON e.id = c.entity_id",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if opted_in(&ctx.config, &row.get::<_, String>(2)?, row.get(3)?) {
                missing.insert(row.get::<_, String>(0)?, row.get::<_, String>(1)?);
            }
        }
    }
    let wanted: BTreeSet<String> = missing.keys().cloned().collect();
    let mut stale = Vec::new();
    let mut unchanged = 0;
    {
        let mut stmt = tx.prepare("SELECT model, hash FROM vectors")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let (stored, hash): (String, String) = (row.get(0)?, row.get(1)?);
            // Other models keep theirs, to be used again if the config goes back to one.
            if !wanted.contains(&hash) {
                stale.push((stored, hash));
            } else if stored == model && missing.remove(&hash).is_some() {
                unchanged += 1;
            }
        }
    }
    for (stored, hash) in &stale {
        tx.execute(
            "DELETE FROM vectors WHERE model = ?1 AND hash = ?2",
            [stored, hash],
        )?;
    }
    let stored_size: Option<usize> = tx
        .query_row(
            "SELECT length(vector) / 4 FROM vectors WHERE model = ?1 LIMIT 1",
            [&model],
            |row| row.get::<_, u32>(0).map(|size| size as usize),
        )
        .optional()?;
    tx.commit()?;

    // No transaction is held while the provider runs, and each vector is kept if a later one fails.
    // An entity may be edited or opted out meanwhile, so each chunk is checked again before it is
    // sent and before its vector is stored.
    let mut embedded = 0;
    let mut size = stored_size;
    let mut inserted = Vec::new();
    for (hash, text) in &missing {
        let tx = schema::write(&mut ctx.conn, &ctx.schema.hash)?;
        let wanted = is_wanted(&tx, &ctx.config, hash)?;
        tx.commit()?;
        if !wanted {
            continue;
        }
        let vector = embed(provider, text)?;
        let expected = *size.get_or_insert(vector.len());
        if vector.len() != expected {
            // Without older vectors there is no telling which size is right, so keep none.
            if stored_size.is_none() {
                for hash in inserted {
                    ctx.conn.execute(
                        "DELETE FROM vectors WHERE model = ?1 AND hash = ?2",
                        [&model, hash],
                    )?;
                }
            }
            bail!(
                "the embedding provider returned {} dimensions instead of {expected}; if the \
                 model changed, change `embeddings.model` and run `rt embed sync`",
                vector.len()
            );
        }
        let blob: Vec<u8> = vector.iter().flat_map(|x| x.to_le_bytes()).collect();
        let tx = schema::write(&mut ctx.conn, &ctx.schema.hash)?;
        if is_wanted(&tx, &ctx.config, hash)? {
            tx.execute(
                "INSERT OR REPLACE INTO vectors (model, hash, vector) VALUES (?1, ?2, ?3)",
                params![model, hash, blob],
            )?;
            embedded += 1;
            inserted.push(hash);
        }
        tx.commit()?;
    }

    let removed = stale.len();
    let value = json!({ "embedded": embedded, "removed": removed, "unchanged": unchanged });
    emit(ctx.json, &value, || {
        format!("embedded {embedded} chunks, removed {removed}, unchanged {unchanged}")
    })
}

/// Whether a current chunk with this content belongs to an entity that is opted in.
fn is_wanted(conn: &Connection, config: &Config, hash: &str) -> Result<bool> {
    let mut stmt = conn.prepare_cached(
        "SELECT e.type, e.embed FROM chunks c JOIN entities e ON e.id = c.entity_id
         WHERE c.hash = ?1",
    )?;
    let mut rows = stmt.query([hash])?;
    while let Some(row) = rows.next()? {
        if opted_in(config, &row.get::<_, String>(0)?, row.get(1)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn embed_set(ctx: &mut Ctx, args: IdArgs, embed: bool) -> Result<()> {
    let tx = ctx.conn.transaction()?;
    embed_set_in_tx(&tx, &ctx.actor, &args.id, embed)?;
    tx.commit()?;
    emit(ctx.json, &embed_value(&args.id, embed), || {
        embed_line(&args.id, embed)
    })
}

pub(crate) fn embed_set_in_tx(tx: &Transaction, actor: &str, id: &str, embed: bool) -> Result<()> {
    if db::load(tx, id)?.embed != Some(embed) {
        db::append(tx, actor, Some(id), Payload::EmbedSet { embed })?;
    }
    Ok(())
}

pub(crate) fn embed_value(id: &str, embed: bool) -> Value {
    json!({ "id": id, "embed": embed })
}

pub(crate) fn embed_line(id: &str, embed: bool) -> String {
    let state = if embed { "enabled" } else { "disabled" };
    format!("{id}: embedding {state}")
}

/// Vectors are only comparable with vectors stored under the same key.
fn model_key(provider: &Embeddings) -> String {
    match provider {
        Embeddings::OpenaiCompat { model, .. } => model.clone(),
        Embeddings::Command { command, model } => model.clone().unwrap_or_else(|| {
            // Joined as before where that is unambiguous, so that stored vectors stay usable.
            if command.iter().any(|a| a.is_empty() || a.contains(' ')) {
                format!("command:{}", json!(command))
            } else {
                command.join(" ")
            }
        }),
    }
}

fn embed(provider: &Embeddings, text: &str) -> Result<Vec<f32>> {
    let vector = match provider {
        Embeddings::OpenaiCompat {
            endpoint,
            model,
            api_key_env,
        } => request(endpoint, model, api_key_env.as_deref(), text)
            .with_context(|| format!("embedding request to {endpoint} failed"))?,
        Embeddings::Command { command, .. } => {
            run(command, text).context("embedding command failed")?
        }
    };
    ensure!(
        !vector.is_empty(),
        "the embedding provider returned an empty vector"
    );
    Ok(vector)
}

fn request(endpoint: &str, model: &str, api_key_env: Option<&str>, text: &str) -> Result<Vec<f32>> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .build()
        .into();
    let mut request = agent.post(endpoint);
    if let Some(key) = api_key_env.and_then(|name| std::env::var(name).ok()) {
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    let reply = request
        .send_json(json!({ "model": model, "input": text }))?
        .body_mut()
        .read_json()?;
    embedding(reply)
}

fn embedding(mut reply: Value) -> Result<Vec<f32>> {
    // Indexing `reply` mutably would panic on a reply of another shape.
    let found = reply.pointer_mut("/data/0/embedding").map(Value::take);
    serde_json::from_value(found.unwrap_or_default())
        .context("no `data[0].embedding` in the response")
}

fn run(command: &[String], text: &str) -> Result<Vec<f32>> {
    let (program, args) = command
        .split_first()
        .context("`embeddings.command` is empty")?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run {program}"))?;
    // The command may exit without reading its stdin; its status tells whether it worked.
    let _ = child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(text.as_bytes());
    let out = child.wait_with_output()?;
    ensure!(out.status.success(), "{program}: {}", out.status);
    serde_json::from_slice(&out.stdout)
        .with_context(|| format!("{program} did not print a JSON float array"))
}

/// Cut a body into pieces of at most `CHUNK` bytes, preferably between paragraphs.
fn split(body: &str) -> Vec<&str> {
    let mut rest = body.trim();
    let mut pieces = Vec::new();
    while rest.len() > CHUNK {
        let head = &rest[..rest.floor_char_boundary(CHUNK)];
        let cut = ["\n\n", "\n", " "]
            .iter()
            .find_map(|separator| head.rfind(separator))
            .unwrap_or(head.len());
        pieces.push(rest[..cut].trim_end());
        rest = rest[cut..].trim_start();
    }
    pieces.push(rest);
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unexpected_replies_are_errors() {
        assert_eq!(
            embedding(json!({ "data": [{ "embedding": [1.0] }] })).unwrap(),
            [1.0]
        );
        for reply in [
            json!({ "data": [] }),
            json!({}),
            json!({ "data": {} }),
            json!([1]),
            json!("no"),
        ] {
            let err = embedding(reply).unwrap_err().to_string();
            assert!(err.contains("data[0].embedding"), "{err}");
        }
    }

    #[test]
    fn model_keys_keep_argument_boundaries() {
        let key = |args: &[&str]| {
            model_key(&Embeddings::Command {
                command: args.iter().map(|a| a.to_string()).collect(),
                model: None,
            })
        };
        assert_eq!(key(&["sh", "fake.sh"]), "sh fake.sh");
        assert_ne!(key(&["sh", "model blue"]), key(&["sh", "model", "blue"]));
        assert_ne!(key(&["a b", "c"]), key(&["a", "b c"]));
    }

    #[test]
    fn split_keeps_paragraphs_and_characters_whole() {
        assert_eq!(split(""), [""]);
        let (a, b) = ("a ".repeat(600), "b ".repeat(600));
        assert_eq!(split(&format!("{a}\n\n{b}")), [a.trim(), b.trim()]);
        let long = "é".repeat(CHUNK);
        assert_eq!(split(&long).concat(), long);
        assert!(split(&long).iter().all(|p| p.len() <= CHUNK));
    }
}
