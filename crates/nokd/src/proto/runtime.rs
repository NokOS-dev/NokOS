//! The runtime candidate goes here: one per prototype branch.

use anyhow::{Result, bail};
use rustix::process::Pid;

use super::Request;

pub const NAME: &str = "none";

#[derive(Debug)]
pub struct Created;

pub fn create(_request: Request) -> Result<Created> {
    bail!("no runtime candidate")
}

pub fn start(_created: &mut Created) -> Result<Pid> {
    bail!("no runtime candidate")
}

pub fn remove(_created: Created) {}
