//! NokOS operator CLI: a thin client for the node management API.

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "nokctl", version, about = "Manage NokOS nodes")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the nokctl version.
    Version,
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Version => println!("nokctl {}", env!("CARGO_PKG_VERSION")),
    }
    // Phase 1 (WBS 1.11): status, logs and reboot against the management API.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
