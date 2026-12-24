use anyhow::{Result, bail};

use crate::Ctx;
use crate::cli::{CommentArgs, EditArgs, GetArgs, IdArgs, LinkArgs, ListArgs, MoveArgs, NewArgs};

pub fn new(_ctx: &mut Ctx, _args: NewArgs) -> Result<()> {
    bail!("not implemented")
}

pub fn get(_ctx: &mut Ctx, _args: GetArgs) -> Result<()> {
    bail!("not implemented")
}

pub fn list(_ctx: &mut Ctx, _args: ListArgs) -> Result<()> {
    bail!("not implemented")
}

pub fn edit(_ctx: &mut Ctx, _args: EditArgs) -> Result<()> {
    bail!("not implemented")
}

pub fn move_state(_ctx: &mut Ctx, _args: MoveArgs) -> Result<()> {
    bail!("not implemented")
}

pub fn link(_ctx: &mut Ctx, _args: LinkArgs) -> Result<()> {
    bail!("not implemented")
}

pub fn unlink(_ctx: &mut Ctx, _args: LinkArgs) -> Result<()> {
    bail!("not implemented")
}

pub fn refs(_ctx: &mut Ctx, _args: IdArgs) -> Result<()> {
    bail!("not implemented")
}

pub fn comment(_ctx: &mut Ctx, _args: CommentArgs) -> Result<()> {
    bail!("not implemented")
}
