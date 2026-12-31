mod fields;
mod workflow;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde::Serialize;
use serde_json::{Value, json};

use crate::cli::{
    ClaimArgs, CommentArgs, EditArgs, GetArgs, IdArgs, LinkArgs, ListArgs, MoveArgs, NewArgs,
};
use crate::config::{Config, View, state_matches};
use crate::event::{Entity, Link, Payload};
use crate::{Conflict, Ctx, db, emit, schema};

pub use fields::{referenced, to_text};

/// A link as seen from one of its ends.
#[derive(Serialize)]
struct Ref {
    rel: String,
    /// `out`, `in`, or `both` for symmetric relations.
    direction: &'static str,
    id: String,
    title: String,
    state: Option<String>,
    #[serde(skip)]
    type_name: String,
}

#[derive(Serialize)]
struct Details {
    #[serde(flatten)]
    entity: Entity,
    refs: Vec<Ref>,
}

/// `edit` or `move` was given a version that is not the current one.
#[derive(Debug)]
pub struct StaleVersion {
    id: String,
    pub expected: i64,
    pub current: i64,
}

impl std::fmt::Display for StaleVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let StaleVersion {
            id,
            expected,
            current,
        } = self;
        write!(
            f,
            "stale version: expected {id} at version {expected}, but it is at version {current}; \
             nothing was changed, re-read it with `rt get {id}` and retry"
        )
    }
}

impl std::error::Error for StaleVersion {}

pub fn new(ctx: &mut Ctx, mut args: NewArgs) -> Result<()> {
    let body = std::mem::take(&mut args.body).read()?.unwrap_or_default();
    let tx = schema::write(&mut ctx.conn, &ctx.schema.hash)?;
    let (id, warnings) = new_in_tx(&tx, &ctx.config, &ctx.actor, args, body)?;
    warn(&warnings);
    finish(tx, &ctx.config, &id, ctx.json)
}

/// Returns the new ID and warnings. The body is passed apart, so that reading it holds no lock.
pub(crate) fn new_in_tx(
    tx: &Transaction,
    config: &Config,
    actor: &str,
    args: NewArgs,
    body: String,
) -> Result<(String, Vec<String>)> {
    check_title(&args.title)?;
    let ty = config.entity_type(&args.type_name)?;
    let workflow = config.workflow_of(&args.type_name);
    let id = db::next_id(tx, &config.prefix_of(&args.type_name))?;
    let created = Payload::EntityCreated {
        fields: fields::initial(tx, &args.type_name, ty, args.fields)?,
        type_name: args.type_name,
        title: args.title,
        body: body.clone(),
        state: workflow.map(|w| w.initial.clone()),
        created_at: args.created_at,
    };
    db::append(tx, actor, Some(&id), created)?;
    let warnings = link_inline_refs(tx, config, actor, &id, &body)?;
    Ok((id, warnings))
}

pub fn edit(ctx: &mut Ctx, mut args: EditArgs) -> Result<()> {
    let body = std::mem::take(&mut args.body).read()?;
    check_edit(&args, body.as_deref())?;
    let tx = schema::begin(&mut ctx.conn, &ctx.config, &ctx.schema, &ctx.actor)?;
    let id = args.id.clone();
    warn(&edit_in_tx(&tx, &ctx.config, &ctx.actor, args, body)?);
    finish(tx, &ctx.config, &id, ctx.json)
}

fn check_edit(args: &EditArgs, body: Option<&str>) -> Result<()> {
    ensure!(
        args.title.is_some() || body.is_some() || !args.fields.is_empty(),
        "nothing to edit: pass --title, --field, --body or --body-file"
    );
    Ok(())
}

pub(crate) fn edit_in_tx(
    tx: &Transaction,
    config: &Config,
    actor: &str,
    args: EditArgs,
    body: Option<String>,
) -> Result<Vec<String>> {
    check_edit(&args, body.as_deref())?;
    let id = args.id.as_str();
    let entity = load_version(tx, id, args.version)?;
    let append = |payload| db::append(tx, actor, Some(id), payload);
    if !args.fields.is_empty() {
        let ty = config.entity_type(&entity.type_name)?;
        let fields = fields::changes(tx, ty, &entity, args.fields)?;
        if !fields.is_empty() {
            append(Payload::FieldsPatched { fields })?;
        }
    }
    if let Some(title) = args.title {
        check_title(&title)?;
        if title != entity.title {
            append(Payload::TitleUpdated { title })?;
        }
    }
    let mut warnings = Vec::new();
    if let Some(body) = body {
        if body != entity.body {
            append(Payload::BodyUpdated { body: body.clone() })?;
        }
        warnings = link_inline_refs(tx, config, actor, id, &body)?;
    }
    Ok(warnings)
}

pub(crate) fn warn(warnings: &[String]) {
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
}

pub fn move_state(ctx: &mut Ctx, args: MoveArgs) -> Result<()> {
    let tx = schema::begin(&mut ctx.conn, &ctx.config, &ctx.schema, &ctx.actor)?;
    let id = args.id.clone();
    move_in_tx(&tx, &ctx.config, &ctx.actor, args)?;
    finish(tx, &ctx.config, &id, ctx.json)
}

pub(crate) fn move_in_tx(
    tx: &Transaction,
    config: &Config,
    actor: &str,
    args: MoveArgs,
) -> Result<()> {
    let entity = match args.version {
        Some(version) => load_version(tx, &args.id, version)?,
        None => db::load(tx, &args.id)?,
    };
    if args.idempotent
        && entity.state.as_ref() == Some(&args.state)
        && config.has_state(&entity.type_name, &args.state)
    {
        return Ok(());
    }
    check_from(config, &entity, &args.from)?;
    if let Some(problem) = workflow::problem(tx, config, &entity, &args.state)? {
        bail!("cannot move {} to `{}`: {problem}", args.id, args.state);
    }
    let moved = Payload::StateTransitioned {
        from: entity.state,
        to: args.state,
    };
    db::append(tx, actor, Some(&args.id), moved)?;
    Ok(())
}

/// The `--from` precondition of `move`.
fn check_from(config: &Config, entity: &Entity, from: &[String]) -> Result<()> {
    // Without a workflow there is no state to compare; the move itself reports that.
    let Some(workflow) = config.workflow_of(&entity.type_name) else {
        return Ok(());
    };
    if from.is_empty() {
        return Ok(());
    }
    let states = workflow.states();
    for pattern in from {
        ensure!(
            states.iter().any(|s| state_matches(pattern, s)),
            "unknown state `{pattern}` in --from (known: {})",
            states.join(", ")
        );
    }
    let current = entity.state.as_deref();
    if current.is_some_and(|s| from.iter().any(|p| state_matches(p, s))) {
        return Ok(());
    }
    bail!(Conflict {
        message: format!(
            "conflict: expected {} in {}, but it is {}; nothing was changed",
            entity.id,
            from.join(" or "),
            current.map_or("in no state".to_string(), |s| format!("in `{s}`")),
        ),
        details: json!({ "expected_states": from, "current_state": current }),
    })
}

/// Selecting and moving happen in one write transaction, so two callers never get the same entity.
pub fn claim(ctx: &mut Ctx, args: ClaimArgs) -> Result<()> {
    let config = &ctx.config;
    let view = |state, filters| View {
        type_name: args.type_name.clone(),
        state,
        filters,
        can_transition_to: None,
    };
    // One view for each value, so that any `--from` matches but every `--where` must.
    for pattern in &args.from {
        config.validate_view(&view(Some(pattern.clone()), BTreeMap::new()))?;
    }
    let wheres: Vec<_> = args
        .filters
        .iter()
        .map(|(name, value)| {
            let filter = (name.clone(), value.clone().into());
            view(None, BTreeMap::from([filter]))
        })
        .collect();
    let mut views: Vec<_> = wheres.iter().collect();
    for view in &views {
        config.validate_view(view)?;
    }
    let of_type = view(None, BTreeMap::new());
    config.validate_view(&of_type)?;
    views.push(&of_type);
    ensure!(
        config
            .types
            .keys()
            .filter(|name| args.type_name.as_ref().is_none_or(|t| t == *name))
            .any(|name| config.has_state(name, &args.to)),
        "unknown state `{}` in --to",
        args.to
    );

    let type_name = args.type_name.as_deref();
    let state = match args.from.as_slice() {
        [only] => Some(only.as_str()),
        _ => None,
    };
    let indexed = indexed_filters(config, type_name, &views);
    let tx = schema::begin(&mut ctx.conn, config, &ctx.schema, &ctx.actor)?;
    'entities: for entity in db::matching(&tx, type_name, state, &indexed)? {
        let from = entity.state.as_deref();
        if !from.is_some_and(|s| args.from.iter().any(|p| state_matches(p, s))) {
            continue;
        }
        for view in &views {
            if !in_view(&tx, config, &entity, view)? {
                continue 'entities;
            }
        }
        if workflow::problem(&tx, config, &entity, &args.to)?.is_some() {
            continue;
        }
        let moved = Payload::StateTransitioned {
            from: entity.state,
            to: args.to,
        };
        db::append(&tx, &ctx.actor, Some(&entity.id), moved)?;
        return finish(tx, config, &entity.id, ctx.json);
    }
    bail!(Conflict {
        message: format!(
            "conflict: nothing in {} can move to `{}`",
            args.from.join(" or "),
            args.to
        ),
        details: json!({ "expected_states": args.from }),
    })
}

pub fn comment(ctx: &mut Ctx, args: CommentArgs) -> Result<()> {
    let tx = ctx.conn.transaction()?;
    let id = args.id.clone();
    comment_in_tx(&tx, &ctx.actor, args)?;
    finish(tx, &ctx.config, &id, ctx.json)
}

pub(crate) fn comment_in_tx(tx: &Transaction, actor: &str, args: CommentArgs) -> Result<()> {
    ensure!(!args.text.trim().is_empty(), "the comment is empty");
    let added = Payload::CommentAdded { text: args.text };
    db::append(tx, actor, Some(&args.id), added)?;
    Ok(())
}

pub fn link(ctx: &mut Ctx, args: LinkArgs) -> Result<()> {
    let tx = schema::write(&mut ctx.conn, &ctx.schema.hash)?;
    link_in_tx(&tx, &ctx.config, &ctx.actor, &args)?;
    tx.commit()?;
    emit_link(ctx.json, "linked", &args)
}

pub(crate) fn link_in_tx(
    tx: &Transaction,
    config: &Config,
    actor: &str,
    args: &LinkArgs,
) -> Result<()> {
    let (src, dst) = check_link(tx, config, &args.src, &args.rel, &args.dst)?;
    add_link(tx, config, actor, &src, &args.rel, &dst)
}

pub fn unlink(ctx: &mut Ctx, args: LinkArgs) -> Result<()> {
    let tx = schema::write(&mut ctx.conn, &ctx.schema.hash)?;
    unlink_in_tx(&tx, &ctx.config, &ctx.actor, &args)?;
    tx.commit()?;
    emit_link(ctx.json, "unlinked", &args)
}

pub(crate) fn unlink_in_tx(
    tx: &Transaction,
    config: &Config,
    actor: &str,
    args: &LinkArgs,
) -> Result<()> {
    let (src, dst) = (db::load(tx, &args.src)?, db::load(tx, &args.dst)?);
    let links = existing_links(config, &src, &args.rel, &dst);
    ensure!(
        !links.is_empty(),
        "no link `{} {} {}`",
        args.src,
        args.rel,
        args.dst
    );
    for (owner, link) in links {
        db::append(tx, actor, Some(owner), Payload::LinkRemoved(link))?;
    }
    Ok(())
}

pub fn refs(ctx: &mut Ctx, args: IdArgs) -> Result<()> {
    let tx = read(&mut ctx.conn)?;
    let entity = db::load(&tx, &args.id)?;
    let refs = refs_of(&tx, &ctx.config, &entity)?;
    emit(ctx.json, &refs, || lines(&refs, ref_line))
}

pub fn get(ctx: &mut Ctx, args: GetArgs) -> Result<()> {
    let tx = read(&mut ctx.conn)?;
    let details = |id: &str| -> Result<Details> {
        let mut entity = db::load(&tx, id)?;
        ctx.config.hide_stale_state(&mut entity);
        let refs = refs_of(&tx, &ctx.config, &entity)?;
        Ok(Details { entity, refs })
    };
    let mut found = vec![details(&args.id)?];
    let mut hop_start = 0;
    for _ in 0..args.context {
        let hop_end = found.len();
        for i in hop_start..hop_end {
            let ids: Vec<_> = found[i].refs.iter().map(|r| r.id.clone()).collect();
            for id in ids {
                if !found.iter().any(|d| d.entity.id == id) {
                    found.push(details(&id)?);
                }
            }
        }
        if found.len() == hop_end {
            break;
        }
        hop_start = hop_end;
    }

    let mut value = json!(found[0]);
    if args.context > 0 {
        value["context"] = json!(found[1..]);
    }
    emit(ctx.json, &value, || {
        let texts: Vec<_> = found.iter().map(details_text).collect();
        texts.join("\n---\n\n")
    })
}

pub fn list(ctx: &mut Ctx, args: ListArgs) -> Result<()> {
    let config = &ctx.config;
    let flags = View {
        type_name: args.type_name,
        state: args.state,
        filters: BTreeMap::new(),
        can_transition_to: None,
    };
    // One view for each `--where`, so that repeating a field does not replace the earlier one.
    let wheres: Vec<_> = args
        .filters
        .into_iter()
        .map(|(name, value)| View {
            type_name: flags.type_name.clone(),
            state: None,
            filters: BTreeMap::from([(name, value.into())]),
            can_transition_to: None,
        })
        .collect();
    for view in std::iter::once(&flags).chain(&wheres) {
        config.validate_view(view)?;
    }
    let mut views: Vec<_> = std::iter::once(&flags).chain(&wheres).collect();
    if let Some(name) = &args.view {
        views.push(config.views.get(name).with_context(|| {
            let known: Vec<_> = config.views.keys().map(String::as_str).collect();
            format!("unknown view `{name}` (known: {})", known.join(", "))
        })?);
    }

    // `in_view` below checks every filter; these only narrow what is read.
    let type_name = views.iter().find_map(|v| v.type_name.as_deref());
    let state = views.iter().find_map(|v| v.state.as_deref());
    let indexed = indexed_filters(config, type_name, &views);
    let tx = read(&mut ctx.conn)?;
    let mut found = Vec::new();
    'entities: for mut entity in db::matching(&tx, type_name, state, &indexed)? {
        config.hide_stale_state(&mut entity);
        let kind = config.types.get(&entity.type_name).map(|t| t.kind);
        if args.kind.is_some() && args.kind != kind {
            continue;
        }
        for view in &views {
            if !in_view(&tx, config, &entity, view)? {
                continue 'entities;
            }
        }
        found.push(entity);
    }

    // Bodies and comments can be long; `rt get` shows them.
    let mut value = json!(found);
    for entity in value.as_array_mut().into_iter().flatten() {
        if let Value::Object(entity) = entity {
            entity.remove("body");
            entity.remove("comments");
        }
    }
    emit(ctx.json, &value, || lines(&found, entity_line))
}

/// For commands that read more than once, so that all of it is from the same moment.
fn read(conn: &mut Connection) -> Result<Transaction<'_>> {
    Ok(conn.transaction_with_behavior(TransactionBehavior::Deferred)?)
}

/// The filters an index can answer.
fn indexed_filters<'a>(
    config: &Config,
    type_name: Option<&str>,
    views: &[&'a View],
) -> Vec<db::FieldFilter<'a>> {
    let Some(ty) = type_name.and_then(|name| config.types.get(name)) else {
        return Vec::new();
    };
    views
        .iter()
        .flat_map(|view| &view.filters)
        .filter_map(|(name, wanted)| {
            let field = ty.fields.get(name).filter(|f| f.unique || f.index)?;
            let value = field.parse(&to_text(wanted)).ok()?;
            let default = field.default.as_ref().and_then(|d| field.check(d).ok());
            (!value.is_null()).then(|| db::FieldFilter {
                name: name.as_str(),
                or_unset: default.as_ref() == Some(&value),
                value,
            })
        })
        .collect()
}

fn in_view(conn: &Connection, config: &Config, entity: &Entity, view: &View) -> Result<bool> {
    if view
        .type_name
        .as_ref()
        .is_some_and(|t| *t != entity.type_name)
    {
        return Ok(false);
    }
    if let Some(pattern) = &view.state
        && !entity
            .state
            .as_ref()
            .is_some_and(|s| crate::config::state_matches(pattern, s))
    {
        return Ok(false);
    }
    for (name, wanted) in &view.filters {
        let field = config
            .types
            .get(&entity.type_name)
            .and_then(|t| t.fields.get(name));
        // A value that is invalid for this type cannot match; another type accepts it.
        if !field.is_some_and(|f| f.matches(entity.fields.get(name), wanted).unwrap_or(false)) {
            return Ok(false);
        }
    }
    match &view.can_transition_to {
        Some(pattern) => workflow::can_move(conn, config, entity, pattern),
        None => Ok(true),
    }
}

/// Call it in the transaction that writes, so that nothing can change in between.
fn load_version(tx: &Transaction, id: &str, expected: i64) -> Result<Entity> {
    let entity = db::load(tx, id)?;
    if entity.version != expected {
        bail!(StaleVersion {
            id: entity.id,
            expected,
            current: entity.version,
        });
    }
    Ok(entity)
}

fn check_title(title: &str) -> Result<()> {
    ensure!(!title.trim().is_empty(), "the title is empty");
    Ok(())
}

/// Commit, then print the entity.
fn finish(tx: Transaction, config: &Config, id: &str, json: bool) -> Result<()> {
    let entity = written(&tx, config, id)?;
    tx.commit()?;
    emit(json, &entity, || entity_line(&entity))
}

/// The entity as a write command reports it.
pub(crate) fn written(conn: &Connection, config: &Config, id: &str) -> Result<Entity> {
    let mut entity = db::load(conn, id)?;
    config.hide_stale_state(&mut entity);
    Ok(entity)
}

/// Load both ends of a link that the relation allows.
fn check_link(
    conn: &Connection,
    config: &Config,
    src: &str,
    rel: &str,
    dst: &str,
) -> Result<(Entity, Entity)> {
    let relation = config.relations.get(rel).with_context(|| {
        let known: Vec<_> = config.relations.keys().map(String::as_str).collect();
        format!("unknown relation `{rel}` (known: {})", known.join(", "))
    })?;
    let (src, dst) = (db::load(conn, src)?, db::load(conn, dst)?);
    ensure!(src.id != dst.id, "cannot link {} to itself", src.id);
    let allowed = |from: &Entity, to: &Entity| {
        relation.from.contains(&from.type_name) && relation.to.contains(&to.type_name)
    };
    ensure!(
        allowed(&src, &dst) || relation.symmetric && allowed(&dst, &src),
        "`{rel}` cannot link {} to {} (from: {}; to: {})",
        src.type_name,
        dst.type_name,
        relation.from.join(", "),
        relation.to.join(", ")
    );
    Ok((src, dst))
}

fn is_symmetric(config: &Config, rel: &str) -> bool {
    config.relations.get(rel).is_some_and(|r| r.symmetric)
}

/// The stored link and its owner. A symmetric one may be stored at either end.
fn existing_links<'a>(
    config: &Config,
    src: &'a Entity,
    rel: &str,
    dst: &'a Entity,
) -> Vec<(&'a str, Link)> {
    let mut ends = vec![(src, dst)];
    if is_symmetric(config, rel) {
        ends.push((dst, src));
    }
    ends.into_iter()
        .map(|(a, b)| (a, new_link(rel, b)))
        .filter(|(a, link)| a.links.contains(link))
        .map(|(a, link)| (a.id.as_str(), link))
        .collect()
}

fn new_link(rel: &str, dst: &Entity) -> Link {
    Link {
        rel: rel.to_string(),
        dst: dst.id.clone(),
    }
}

/// Does nothing if the link exists.
fn add_link(
    tx: &Transaction,
    config: &Config,
    actor: &str,
    src: &Entity,
    rel: &str,
    dst: &Entity,
) -> Result<()> {
    if existing_links(config, src, rel, dst).is_empty() {
        let added = Payload::LinkAdded(new_link(rel, dst));
        db::append(tx, actor, Some(&src.id), added)?;
    }
    Ok(())
}

/// Whether the text is a configured prefix and a number.
fn is_id(config: &Config, text: &str) -> bool {
    config.types.keys().any(|name| {
        text.strip_prefix(&config.prefix_of(name))
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Link to every `[[ID]]` in the body. One that cannot be linked is only a warning,
/// because the text may not be meant as a reference. Returns the warnings.
fn link_inline_refs(
    tx: &Transaction,
    config: &Config,
    actor: &str,
    id: &str,
    body: &str,
) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    let Some(rel) = &config.inline_refs else {
        return Ok(warnings);
    };
    let targets: BTreeSet<_> = body
        .split("[[")
        .skip(1)
        .filter_map(|rest| Some(rest.split_once("]]")?.0))
        // Text with spaces, such as `[[ -f x ]]`, is only meant as a reference if it is an ID.
        .filter(|target| {
            !target.is_empty() && (!target.contains(char::is_whitespace) || is_id(config, target))
        })
        .collect();
    for target in targets {
        match check_link(tx, config, id, rel, target) {
            Ok((src, dst)) => add_link(tx, config, actor, &src, rel, &dst)?,
            Err(err) => warnings.push(format!("[[{target}]] not linked: {err:#}")),
        }
    }
    Ok(warnings)
}

fn refs_of(conn: &Connection, config: &Config, entity: &Entity) -> Result<Vec<Ref>> {
    let outgoing = entity
        .links
        .iter()
        .map(|link| (link.rel.clone(), "out", link.dst.clone()));
    let incoming = db::incoming(conn, &entity.id)?
        .into_iter()
        .map(|(rel, src)| (rel, "in", src));
    let refs: BTreeSet<_> = outgoing
        .chain(incoming)
        .map(|(rel, direction, id)| match is_symmetric(config, &rel) {
            true => (rel, "both", id),
            false => (rel, direction, id),
        })
        .collect();
    refs.into_iter()
        .map(|(rel, direction, id)| {
            let mut other = db::load(conn, &id)?;
            config.hide_stale_state(&mut other);
            Ok(Ref {
                rel,
                direction,
                id,
                title: other.title,
                state: other.state,
                type_name: other.type_name,
            })
        })
        .collect()
}

fn emit_link(json: bool, verb: &str, args: &LinkArgs) -> Result<()> {
    emit(json, &link_value(args), || link_line(verb, args))
}

pub(crate) fn link_value(LinkArgs { src, rel, dst }: &LinkArgs) -> Value {
    json!({ "src": src, "rel": rel, "dst": dst })
}

pub(crate) fn link_line(verb: &str, LinkArgs { src, rel, dst }: &LinkArgs) -> String {
    format!("{verb} {src} {rel} {dst}")
}

fn lines<T>(items: &[T], line: impl Fn(&T) -> String) -> String {
    items.iter().map(line).collect::<Vec<_>>().join("\n")
}

pub(crate) fn entity_line(e: &Entity) -> String {
    let id = format!("{} v{}", e.id, e.version);
    line(&id, e.state.as_deref(), &e.title)
}

fn ref_line(r: &Ref) -> String {
    let arrow = match r.direction {
        "out" => "->",
        "in" => "<-",
        _ => "--",
    };
    let other = line(&r.id, r.state.as_deref(), &r.title);
    format!("{} {arrow} {other}", r.rel)
}

fn line(id: &str, state: Option<&str>, title: &str) -> String {
    match state {
        Some(state) => format!("{id} [{state}] {title}"),
        None => format!("{id} {title}"),
    }
}

fn details_text(details: &Details) -> String {
    let e = &details.entity;
    let mut out = format!(
        "{}\ntype: {}\ncreated: {}\n",
        entity_line(e),
        e.type_name,
        e.created_at
    );
    for (name, value) in &e.fields {
        out += &format!("{name}: {}\n", to_text(value));
    }
    if !e.body.is_empty() {
        out += &format!("\n{}\n", e.body.trim_end());
    }
    if !details.refs.is_empty() {
        out += &format!("\nlinks:\n{}\n", lines(&details.refs, ref_line));
    }
    if !e.comments.is_empty() {
        let comments = lines(&e.comments, |c| format!("{} {}: {}", c.ts, c.actor, c.text));
        out += &format!("\ncomments:\n{comments}\n");
    }
    out
}
