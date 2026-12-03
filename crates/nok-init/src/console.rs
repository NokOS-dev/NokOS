//! Standard input and output on the system console.

use std::fs::OpenOptions;
use std::io;

use rustix::stdio::{dup2_stderr, dup2_stdin, dup2_stdout};

/// Points stdin, stdout and stderr at `/dev/console`; needs `/dev` to be mounted.
///
/// The kernel normally does this already. It cannot when the root filesystem
/// has no `/dev/console` node.
pub fn attach() -> io::Result<()> {
    let console = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/console")?;
    dup2_stdin(&console)?;
    dup2_stdout(&console)?;
    dup2_stderr(&console)?;
    Ok(())
}
