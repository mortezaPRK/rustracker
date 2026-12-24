use anyhow::{Result, bail};

use crate::Ctx;
use crate::cli::{CompactArgs, DiffArgs, LogArgs};

pub fn log(_ctx: &mut Ctx, _args: LogArgs) -> Result<()> {
    bail!("not implemented")
}

pub fn diff(_ctx: &mut Ctx, _args: DiffArgs) -> Result<()> {
    bail!("not implemented")
}

pub fn compact(_ctx: &mut Ctx, _args: CompactArgs) -> Result<()> {
    bail!("not implemented")
}
