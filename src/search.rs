use anyhow::{Result, bail};
use rusqlite::Transaction;

use crate::Ctx;
use crate::cli::{IdArgs, SearchArgs};
use crate::event::Entity;

/// Search tables, created on every open (use `IF NOT EXISTS`).
pub const SCHEMA: &str = "";

/// Called after every change to an entity, in the same transaction.
pub fn index(_tx: &Transaction, _entity: &Entity) -> Result<()> {
    Ok(())
}

/// Called by `rt rebuild` before every entity is indexed again.
pub fn clear(_tx: &Transaction) -> Result<()> {
    Ok(())
}

pub fn search(_ctx: &mut Ctx, _args: SearchArgs) -> Result<()> {
    bail!("not implemented")
}

pub fn embed_sync(_ctx: &mut Ctx) -> Result<()> {
    bail!("not implemented")
}

pub fn embed_set(_ctx: &mut Ctx, _args: IdArgs, _embed: bool) -> Result<()> {
    bail!("not implemented")
}
