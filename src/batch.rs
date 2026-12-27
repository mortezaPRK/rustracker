//! Runs several write commands in one transaction.

use std::collections::BTreeSet;
use std::io::Read;

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::{Parser, Subcommand};
use rusqlite::Transaction;
use serde_json::{Value, json};

use crate::cli::{BodyArgs, CommentArgs, EditArgs, IdArgs, LinkArgs, MoveArgs, NewArgs};
use crate::config::{Config, FieldType};
use crate::{Ctx, db, emit, entities, schema, search};

/// The step that made a batch fail, counted from 0.
#[derive(Debug)]
pub struct BatchError {
    pub step: usize,
    pub source: anyhow::Error,
}

impl std::fmt::Display for BatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "batch step {}: {:#}", self.step, self.source)
    }
}

impl std::error::Error for BatchError {}

/// One step: the arguments of `rt` without the global flags.
#[derive(Parser)]
#[command(name = "rt batch", no_binary_name = true)]
struct Step {
    #[command(subcommand)]
    command: StepCommand,
}

#[derive(Subcommand)]
enum StepCommand {
    New(NewArgs),
    Edit(EditArgs),
    Move(MoveArgs),
    Link(LinkArgs),
    Unlink(LinkArgs),
    Comment(CommentArgs),
    Embed {
        #[command(subcommand)]
        command: StepEmbed,
    },
}

#[derive(Subcommand)]
enum StepEmbed {
    Enable(IdArgs),
    Disable(IdArgs),
}

/// What a step reports, as the command would on its own.
struct Done {
    value: Value,
    text: String,
    /// The ID that `$N` stands for.
    created: Option<String>,
    /// Printed only if the batch commits, so that a failure leaves one error on stderr.
    warnings: Vec<String>,
}

/// A parsed step, with the body of `new` or `edit` already read.
struct Prepared {
    command: StepCommand,
    body: Option<String>,
}

pub fn run(ctx: &mut Ctx) -> Result<()> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("cannot read the batch from stdin")?;
    // Everything is parsed, and body files are read, before the write lock is taken.
    let steps = split(&input)?
        .into_iter()
        .enumerate()
        .map(|(step, args)| parse(args).map_err(|source| BatchError { step, source }))
        .collect::<Result<Vec<_>, _>>()?;

    let tx = schema::begin(&mut ctx.conn, &ctx.config, &ctx.schema, &ctx.actor)?;
    let mut done: Vec<Done> = Vec::new();
    for (step, prepared) in steps.into_iter().enumerate() {
        // Returning drops the transaction, which rolls every step back.
        let result = execute(&tx, &ctx.config, &ctx.actor, prepared, &done)
            .map_err(|source| BatchError { step, source })?;
        done.push(result);
    }
    tx.commit()?;
    for result in &done {
        entities::warn(&result.warnings);
    }

    // Text output of an empty batch is nothing, not an empty line.
    if done.is_empty() && !ctx.json {
        return Ok(());
    }
    let values: Vec<_> = done.iter().map(|d| &d.value).collect();
    emit(ctx.json, &values, || {
        let lines: Vec<_> = done.iter().map(|d| d.text.as_str()).collect();
        lines.join("\n")
    })
}

/// The input is either one array of steps, or one step after another.
fn split(input: &str) -> Result<Vec<Value>> {
    // A syntax error inside one outer array cannot be attributed to a step.
    let outer = input
        .trim_start()
        .strip_prefix('[')
        .is_some_and(|rest| rest.trim_start().starts_with('['));
    let mut values = Vec::new();
    for value in serde_json::Deserializer::from_str(input).into_iter::<Value>() {
        match value.context("the batch is not valid JSON") {
            Ok(value) => values.push(value),
            Err(source) if outer => return Err(source),
            Err(source) => {
                let step = values.len();
                bail!(BatchError { step, source });
            }
        }
    }
    // Only the first member is checked, so that a bad later one is reported as its own step.
    if let [Value::Array(steps)] = values.as_mut_slice()
        && steps.first().is_none_or(Value::is_array)
    {
        return Ok(std::mem::take(steps));
    }
    Ok(values)
}

fn parse(args: Value) -> Result<Prepared> {
    let args: Vec<String> =
        serde_json::from_value(args).context("a step must be an array of strings")?;
    let mut step = Step::try_parse_from(args).map_err(|err| {
        let text = err.render().to_string();
        anyhow!("{}", text.trim().trim_start_matches("error: "))
    })?;
    let body = match &mut step.command {
        StepCommand::New(args) => read(&mut args.body)?,
        StepCommand::Edit(args) => read(&mut args.body)?,
        _ => None,
    };
    Ok(Prepared {
        command: step.command,
        body,
    })
}

fn read(body: &mut BodyArgs) -> Result<Option<String>> {
    ensure!(
        !body
            .body_file
            .as_ref()
            .is_some_and(|path| path.as_os_str() == "-"),
        "`--body-file -` cannot be used in a batch, which is read from stdin"
    );
    std::mem::take(body).read()
}

fn execute(
    tx: &Transaction,
    config: &Config,
    actor: &str,
    Prepared { command, body }: Prepared,
    done: &[Done],
) -> Result<Done> {
    let entity = |id: &str, created: bool| -> Result<Done> {
        let entity = entities::written(tx, config, id)?;
        Ok(Done {
            text: entities::entity_line(&entity),
            value: json!(entity),
            created: created.then(|| id.to_string()),
            warnings: Vec::new(),
        })
    };
    let link = |verb, args: &LinkArgs| Done {
        value: entities::link_value(args),
        text: entities::link_line(verb, args),
        created: None,
        warnings: Vec::new(),
    };
    match command {
        StepCommand::New(mut args) => {
            resolve_fields(config, &args.type_name, &mut args.fields, done)?;
            let body = resolve_body(config, body.unwrap_or_default(), done);
            let (id, warnings) = entities::new_in_tx(tx, config, actor, args, body)?;
            Ok(Done {
                warnings,
                ..entity(&id, true)?
            })
        }
        StepCommand::Edit(mut args) => {
            resolve(&mut args.id, done)?;
            if !args.fields.is_empty() {
                let type_name = db::load(tx, &args.id)?.type_name;
                resolve_fields(config, &type_name, &mut args.fields, done)?;
            }
            let body = body.map(|body| resolve_body(config, body, done));
            let id = args.id.clone();
            let warnings = entities::edit_in_tx(tx, config, actor, args, body)?;
            Ok(Done {
                warnings,
                ..entity(&id, false)?
            })
        }
        StepCommand::Move(mut args) => {
            resolve(&mut args.id, done)?;
            let id = args.id.clone();
            entities::move_in_tx(tx, config, actor, args)?;
            entity(&id, false)
        }
        StepCommand::Comment(mut args) => {
            resolve(&mut args.id, done)?;
            let id = args.id.clone();
            entities::comment_in_tx(tx, actor, args)?;
            entity(&id, false)
        }
        StepCommand::Link(mut args) => {
            resolve(&mut args.src, done)?;
            resolve(&mut args.dst, done)?;
            entities::link_in_tx(tx, config, actor, &args)?;
            Ok(link("linked", &args))
        }
        StepCommand::Unlink(mut args) => {
            resolve(&mut args.src, done)?;
            resolve(&mut args.dst, done)?;
            entities::unlink_in_tx(tx, config, actor, &args)?;
            Ok(link("unlinked", &args))
        }
        StepCommand::Embed { command } => {
            let (mut args, embed) = match command {
                StepEmbed::Enable(args) => (args, true),
                StepEmbed::Disable(args) => (args, false),
            };
            resolve(&mut args.id, done)?;
            search::embed_set_in_tx(tx, actor, &args.id, embed)?;
            Ok(Done {
                value: search::embed_value(&args.id, embed),
                text: search::embed_line(&args.id, embed),
                created: None,
                warnings: Vec::new(),
            })
        }
    }
}

/// The step number of a `$N` back-reference.
fn back_reference(text: &str) -> Option<&str> {
    text.strip_prefix('$')
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Replace `$N` with the ID that step N created. Other text is left alone.
fn resolve(id: &mut String, done: &[Done]) -> Result<()> {
    let Some(n) = back_reference(id) else {
        return Ok(());
    };
    let Some(step) = n.parse::<usize>().ok().and_then(|n| done.get(n)) else {
        bail!("`{id}` does not refer to an earlier step");
    };
    *id = step
        .created
        .clone()
        .with_context(|| format!("`{id}` refers to a step that created no entity"))?;
    Ok(())
}

/// Resolve back-references in `ref` fields. Unknown types and fields are reported later.
fn resolve_fields(
    config: &Config,
    type_name: &str,
    fields: &mut [(String, String)],
    done: &[Done],
) -> Result<()> {
    let Some(ty) = config.types.get(type_name) else {
        return Ok(());
    };
    let mut seen = BTreeSet::new();
    // Backwards: the last value given for a field wins, and the others are not looked at.
    for (name, text) in fields.iter_mut().rev() {
        if !seen.insert(name.as_str()) {
            continue;
        }
        let Some(field) = ty.fields.get(name) else {
            continue;
        };
        if !holds_refs(&field.ty) || !text.contains('$') {
            continue;
        }
        if let Ok(mut value) = field.parse(text) {
            resolve_value(&mut value, done).with_context(|| format!("field `{name}`"))?;
            *text = entities::to_text(&value);
        }
    }
    Ok(())
}

fn holds_refs(ty: &FieldType) -> bool {
    match ty {
        FieldType::Ref => true,
        FieldType::List(item) => holds_refs(item),
        _ => false,
    }
}

fn resolve_value(value: &mut Value, done: &[Done]) -> Result<()> {
    match value {
        Value::String(id) => resolve(id, done),
        Value::Array(values) => values.iter_mut().try_for_each(|v| resolve_value(v, done)),
        _ => Ok(()),
    }
}

/// Replace `[[$N]]` in a body, so that the stored text names the entity it links to. Anything
/// that does not resolve is ordinary text.
fn resolve_body(config: &Config, body: String, done: &[Done]) -> String {
    if config.inline_refs.is_none() || !body.contains("[[$") {
        return body;
    }
    let mut parts = body.split("[[$");
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let resolved = part.split_once("]]").and_then(|(n, rest)| {
            let mut id = format!("${n}");
            resolve(&mut id, done).ok()?;
            (!id.starts_with('$')).then_some((id, rest))
        });
        out += &match resolved {
            Some((id, rest)) => format!("[[{id}]]{rest}"),
            None => format!("[[${part}"),
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn step_parser_is_valid() {
        Step::command().debug_assert();
    }
}
