//! NokOS operator CLI: a thin client for the node management API.

mod client;
mod containers;
mod node;
mod output;
mod timeline;

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use nok_api::v1::{
    GetBootTimelineRequest, GetVersionRequest, LogSource, PowerOffRequest, RebootRequest,
    StreamLogsRequest,
};
use tonic::Code;

use crate::client::{Error, answer, connect};
use crate::node::Node;
use crate::output::printable;

/// The largest number the server accepts.
const MAX_TAIL: u32 = 10_000;
/// For all past log lines together.
const PAST_LOGS_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Parser)]
#[command(name = "nokctl", version, about = "Manage NokOS nodes")]
struct Cli {
    #[command(flatten)]
    target: TargetArgs,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Args)]
struct TargetArgs {
    /// Node to manage: host, host:port, IPv6 or [IPv6]:port. The default port is
    /// 50443. The certificate of the node must be valid for this host.
    #[arg(long, global = true)]
    node: Option<Node>,
    /// CA of the node (PEM) [default: ~/.config/nokos/ca.crt]
    #[arg(long, global = true)]
    ca: Option<PathBuf>,
    /// Your certificate (PEM) [default: ~/.config/nokos/client.crt]
    #[arg(long, global = true)]
    cert: Option<PathBuf>,
    /// Your private key (PEM, mode 0600) [default: ~/.config/nokos/client.key]
    #[arg(long, global = true)]
    key: Option<PathBuf>,
}

impl TargetArgs {
    fn node(&self) -> Result<&Node, Error> {
        self.node
            .as_ref()
            .ok_or_else(|| Error::Usage("--node is needed".into()))
    }

    fn paths(&self) -> Result<client::Paths, Error> {
        let path = |given: &Option<PathBuf>, name: &str| match given {
            Some(path) => Ok(path.clone()),
            None => std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".config/nokos").join(name))
                .ok_or_else(|| Error::Usage(format!("HOME is not set: give the path of {name}"))),
        };
        Ok(client::Paths {
            ca: path(&self.ca, "ca.crt")?,
            cert: path(&self.cert, "client.crt")?,
            key: path(&self.key, "client.key")?,
        })
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the version of nokctl and, with --node, of the node.
    Version,
    /// Print the logs of a node (kernel, nok-init, nokd) or of a container.
    Logs {
        /// kernel, nok-init, nokd, or a container ID.
        #[arg(value_parser = log_target)]
        source: Target,
        /// How many past lines to print.
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_TAIL)))]
        tail: u32,
        /// Keep printing new lines. The node ends this after one hour, and
        /// for a container also once it has ended.
        #[arg(long, short)]
        follow: bool,
    },
    /// Reboot a node.
    Reboot {
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Power off a node.
    Poweroff {
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Print when each boot stage of a node was reached, in seconds since its
    /// kernel started.
    BootTimeline,
    /// Download an image to a node for debug containers (admin).
    Pull {
        /// Such as busybox:1.37 or ghcr.io/org/tool@sha256:...
        image: String,
    },
    /// Start a debug container from a pulled image (admin). Prints its ID.
    Run(containers::RunArgs),
    /// List the containers of a node.
    Ps,
    /// Stop a container: SIGTERM, then SIGKILL after the timeout (admin).
    Stop {
        #[arg(value_parser = containers::container_id)]
        id: String,
        /// Seconds before SIGKILL, at most 300.
        #[arg(long, short, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=300))]
        timeout: u32,
    },
    /// Remove a stopped container and its files (admin).
    Rm {
        #[arg(value_parser = containers::container_id)]
        id: String,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Source {
    Kernel,
    NokInit,
    Nokd,
}

/// What `logs` prints.
#[derive(Debug, Clone)]
enum Target {
    Node(Source),
    Container(String),
}

fn log_target(text: &str) -> Result<Target, String> {
    if let Ok(source) = Source::from_str(text, false) {
        return Ok(Target::Node(source));
    }
    containers::container_id(text)
        .map(Target::Container)
        .map_err(|e| format!("not kernel, nok-init or nokd, nor a container ID: {e}"))
}

impl From<Source> for LogSource {
    fn from(source: Source) -> Self {
        match source {
            Source::Kernel => LogSource::Kernel,
            Source::NokInit => LogSource::NokInit,
            Source::Nokd => LogSource::Nokd,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Output);
    match runtime.and_then(|runtime| runtime.block_on(run(cli))) {
        Ok(()) => ExitCode::SUCCESS,
        // The reader of the output, such as `head`, has seen enough.
        Err(Error::Output(e)) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            // Errors can contain text from the node.
            let _ = writeln!(io::stderr(), "nokctl: {}", printable(&e.to_string()));
            ExitCode::from(e.exit_code())
        }
    }
}

async fn run(cli: Cli) -> Result<(), Error> {
    let target = &cli.target;
    match cli.command {
        Command::Version => {
            print(&format!("nokctl {}", env!("CARGO_PKG_VERSION")))?;
            if target.node.is_some() {
                let mut client = connect(target.node()?, &target.paths()?).await?;
                let version = answer(client.get_version(GetVersionRequest {})).await?;
                print(&format!("nokd {}", version.into_inner().version))?;
            }
            Ok(())
        }
        Command::Logs {
            source: Target::Container(id),
            tail,
            follow,
        } => {
            let mut client = connect(target.node()?, &target.paths()?).await?;
            let mut count = 0;
            let printing = containers::logs(&mut client, id, tail, follow, |line| {
                count += 1;
                if !follow && count > tail {
                    return Err(Error::TooManyLines);
                }
                print(line)
            });
            if follow {
                printing.await?;
                let _ = writeln!(io::stderr(), "nokctl: the container's log ended");
                return Ok(());
            }
            match tokio::time::timeout(PAST_LOGS_TIMEOUT, printing).await {
                Ok(result) => result,
                Err(_) => Err(Error::Timeout(PAST_LOGS_TIMEOUT)),
            }
        }
        Command::Logs {
            source: Target::Node(source),
            tail,
            follow,
        } if follow => logs(target, source, tail, follow).await,
        Command::Logs {
            source: Target::Node(source),
            tail,
            follow,
        } => {
            let printing = logs(target, source, tail, follow);
            match tokio::time::timeout(PAST_LOGS_TIMEOUT, printing).await {
                Ok(result) => result,
                Err(_) => Err(Error::Timeout(PAST_LOGS_TIMEOUT)),
            }
        }
        Command::Reboot { yes } => {
            confirm(target.node()?, "reboot", yes)?;
            let mut client = connect(target.node()?, &target.paths()?).await?;
            answer(client.reboot(RebootRequest {}))
                .await
                .map_err(Error::of_change)?;
            print(&format!("{}: reboot requested", target.node()?))
        }
        Command::Poweroff { yes } => {
            confirm(target.node()?, "power off", yes)?;
            let mut client = connect(target.node()?, &target.paths()?).await?;
            answer(client.power_off(PowerOffRequest {}))
                .await
                .map_err(Error::of_change)?;
            print(&format!("{}: power off requested", target.node()?))
        }
        Command::BootTimeline => {
            let mut client = connect(target.node()?, &target.paths()?).await?;
            let timeline = answer(client.get_boot_timeline(GetBootTimelineRequest {}))
                .await
                .map_err(|e| match e {
                    Error::Node {
                        code: Code::Unimplemented,
                        ..
                    } => Error::Node {
                        code: Code::Unimplemented,
                        message: "this node has no boot timeline; its nokd is older".into(),
                    },
                    other => other,
                })?;
            for line in timeline::lines(&timeline.into_inner()) {
                print(&line)?;
            }
            Ok(())
        }
        Command::Pull { image } => {
            let mut client = connect(target.node()?, &target.paths()?).await?;
            print(&containers::pull(&mut client, image).await?)
        }
        Command::Run(args) => {
            let mut client = connect(target.node()?, &target.paths()?).await?;
            print(&containers::run(&mut client, args).await?)
        }
        Command::Ps => {
            let mut client = connect(target.node()?, &target.paths()?).await?;
            let list = containers::list(&mut client).await?;
            let rows: Vec<Vec<String>> = containers::table(&list)
                .into_iter()
                .map(|row| row.iter().map(|cell| printable(cell)).collect())
                .collect();
            for line in containers::columns(&rows) {
                print(&line)?;
            }
            Ok(())
        }
        Command::Stop { id, timeout } => {
            let mut client = connect(target.node()?, &target.paths()?).await?;
            print(&containers::stop(&mut client, id, timeout).await?)
        }
        Command::Rm { id } => {
            let mut client = connect(target.node()?, &target.paths()?).await?;
            print(&containers::remove(&mut client, id).await?)
        }
    }
}

async fn logs(target: &TargetArgs, source: Source, tail: u32, follow: bool) -> Result<(), Error> {
    let mut client = connect(target.node()?, &target.paths()?).await?;
    let request = StreamLogsRequest {
        source: LogSource::from(source) as i32,
        tail_lines: tail,
        follow,
    };
    let mut stream = answer(client.stream_logs(request)).await?.into_inner();
    let mut count = 0;
    loop {
        // New lines can take any time to appear; past lines cannot.
        let message = if follow {
            stream.message().await?
        } else {
            answer(stream.message()).await?
        };
        let Some(message) = message else {
            break;
        };
        count += 1;
        if !follow && count > tail {
            return Err(Error::TooManyLines);
        }
        print(&message.line)?;
    }
    if follow {
        let _ = writeln!(io::stderr(), "nokctl: the node ended the log stream");
    }
    Ok(())
}

/// Prints one line; `text` can come from the node.
fn print(text: &str) -> Result<(), Error> {
    writeln!(io::stdout(), "{}", printable(text)).map_err(Error::Output)
}

fn confirm(node: &Node, action: &str, yes: bool) -> Result<(), Error> {
    if yes {
        return Ok(());
    }
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(Error::Usage(format!(
            "{action} needs confirmation in a terminal, or --yes"
        )));
    }
    ask(node, action, &mut stdin.lock(), &mut io::stderr())
}

/// The name of the node must be typed, so that the wrong node is noticed.
fn ask(
    node: &Node,
    action: &str,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<(), Error> {
    write!(
        output,
        "This will {action} {node}. Type {} to continue: ",
        node.host
    )
    .and_then(|()| output.flush())
    .map_err(Error::Output)?;
    let mut line = String::new();
    input
        .take(1024)
        .read_line(&mut line)
        .map_err(|e| Error::Usage(format!("cannot read the confirmation: {e}")))?;
    if line.trim() == node.host {
        return Ok(());
    }
    Err(Error::Usage("not confirmed, nothing was done".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn bad_arguments_are_refused() {
        for args in [
            &["nokctl", "logs"][..],
            &["nokctl", "logs", "../kubelet"],
            &["nokctl", "run"],
            &["nokctl", "run", "--name", "nokd", "busybox"],
            &["nokctl", "run", "--memory", "lots", "busybox"],
            &["nokctl", "run", "--network", "bridge", "busybox"],
            &["nokctl", "stop", "a", "--timeout", "301"],
            &["nokctl", "rm", "a/b"],
            &["nokctl", "logs", "nokd", "--tail", "0"],
            &["nokctl", "logs", "nokd", "--tail", "10001"],
            &["nokctl", "--node", "http://node", "version"],
            &["nokctl", "--insecure", "version"],
        ] {
            assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
        }
        let args = ["nokctl", "logs", "nok-init", "-f", "--node", "node1"];
        assert!(Cli::try_parse_from(args).is_ok());
    }

    #[test]
    fn logs_take_node_logs_or_a_container() {
        let target = |name: &str| match Cli::try_parse_from(["nokctl", "logs", name]) {
            Ok(Cli {
                command: Command::Logs { source, .. },
                ..
            }) => source,
            other => panic!("{other:?}"),
        };
        assert!(matches!(target("nok-init"), Target::Node(Source::NokInit)));
        assert!(matches!(target("kubelet"), Target::Container(id) if id == "kubelet"));
    }

    #[test]
    fn run_keeps_the_command_with_its_options() {
        let args = [
            "nokctl",
            "run",
            "-e",
            "A=1",
            "--network",
            "host",
            "busybox",
            "sh",
            "-c",
            "ls -l",
        ];
        let Ok(Cli {
            command: Command::Run(run),
            ..
        }) = Cli::try_parse_from(args)
        else {
            panic!("not parsed");
        };
        let text = format!("{run:?}");
        assert!(text.contains(r#"args: ["sh", "-c", "ls -l"]"#), "{text}");
        assert!(text.contains("Host"), "{text}");
    }

    #[test]
    fn confirmation_needs_the_host_of_the_node() {
        let node: Node = "node1:99".parse().unwrap();
        let try_input = |input: &str| {
            let mut shown = Vec::new();
            let result = ask(&node, "reboot", &mut input.as_bytes(), &mut shown);
            let shown = String::from_utf8(shown).unwrap();
            assert!(shown.contains("reboot node1:99"), "{shown}");
            result
        };
        assert!(try_input("node1\n").is_ok());
        for input in ["", "\n", "y\n", "yes\n", "node2\n", "node1 node2\n"] {
            let error = try_input(input).unwrap_err();
            assert_eq!(error.exit_code(), 2, "{input:?}");
        }
    }
}
