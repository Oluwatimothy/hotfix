//! `hotfix`: fixes the kernels of a virtax cluster's machines without restarting one.

/// Prints a line. A rollout does not end in the middle because nobody reads that any more.
macro_rules! tell {
    ($($what:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($what)*);
    }};
}

mod fleet;
mod forge;
mod keys;
mod serve;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use hotfix_fleet::{Go, Halt, Manner, Tried};

/// Fixes the kernels of a virtax cluster's machines without restarting one.
#[derive(Parser)]
#[command(version, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// What the end of a command says to a script.
const ENDS: &str = "Ends with 0 if every machine is as wanted, or will be once it wakes, with 1 if one is not, and with 2 \
    if that could not be tried. Machines that there is nothing to be done for are listed as left alone, and do not count.";

#[derive(Subcommand)]
enum Command {
    /// Print the public half of the key that fixes are signed with, and make one first if there is none
    Key,
    /// Make a fix out of changes to Linux, or say why it cannot be one
    Forge(ForgeArgs),
    /// Show what a fix changes
    Show {
        /// The fix's file
        file: PathBuf,
    },
    #[command(after_help = ENDS)]
    /// Have every machine's kernel run the fixes of a directory, and nothing else of ours
    Roll {
        #[command(flatten)]
        wanted: WantedArgs,
        /// How long the machines of one wave run on before the next is told, in milliseconds
        #[arg(long, default_value_t = 1000)]
        soak: u64,
        /// Wake the machines that sleep without them, and put each back to sleep once it has them
        #[arg(long)]
        wake: bool,
        /// Do not try it on a copy of a machine first
        #[arg(long)]
        unrehearsed: bool,
        /// Take every fix away from every machine, if the directory is empty
        #[arg(long)]
        undo_all: bool,
    },
    /// Try the fixes of a directory on a copy of a machine, which itself is not touched
    Rehearse {
        #[command(flatten)]
        wanted: WantedArgs,
        /// The machine to copy
        #[arg(long)]
        on: String,
        /// How long the copy runs on with them, in milliseconds
        #[arg(long, default_value_t = 1000)]
        soak: u64,
    },
    /// Make points anew with the fixes of a directory in their memory, for the machines that are yet to be made from them
    Bake {
        #[command(flatten)]
        wanted: WantedArgs,
        /// The points, by id or name; every one that needs it, if none is given
        points: Vec<String>,
        /// How long a machine made from the old point runs on with them first, in milliseconds
        #[arg(long, default_value_t = 1000)]
        soak: u64,
    },
    /// Keep every machine as a directory says for as long as this runs, and show it on a page
    Serve {
        #[command(flatten)]
        wanted: WantedArgs,
        /// Where the page is
        #[arg(long, default_value = "127.0.0.1:7475")]
        listen: SocketAddr,
        /// How long the machines of one wave run on before the next is told, in milliseconds
        #[arg(long, default_value_t = 1000)]
        soak: u64,
        /// Wake the machines that sleep without them, and put each back to sleep once it has them
        #[arg(long)]
        wake: bool,
        /// Do not try it on a copy of a machine first
        #[arg(long)]
        unrehearsed: bool,
    },
    #[command(after_help = ENDS)]
    /// Show how every machine stands against the fixes of a directory, as its kernel says now
    Status {
        #[command(flatten)]
        wanted: WantedArgs,
    },
}

#[derive(Args)]
struct ForgeArgs {
    /// What people will know the fix by, the same for every kernel it is made for
    name: String,
    /// The changes, in their order: a commit of --linux, or the file of a patch
    #[arg(required = true)]
    changes: Vec<String>,
    /// The kernel: the tree that virtax's guest/linux/build left
    #[arg(long, env = "HOTFIX_KERNEL")]
    kernel: PathBuf,
    /// The image that virtax's guest/linux/build made it with
    #[arg(long, env = "HOTFIX_BUILDER")]
    builder: String,
    /// A git repository of Linux, to take commits from
    #[arg(long, env = "HOTFIX_LINUX")]
    linux: Option<PathBuf>,
    /// A program that ends with 0 on a kernel that has the fix and with 1 on one that needs it
    #[arg(long)]
    probe: Option<PathBuf>,
    /// Where to put the fix
    #[arg(long, short, default_value = ".")]
    out: PathBuf,
}

#[derive(Args)]
struct WantedArgs {
    /// The directory of the fixes that are to be in force
    fixes: PathBuf,
    /// The name the cluster's configuration has the agent under
    #[arg(long, default_value = "hotfix")]
    service: String,
    /// The public keys of who may sign a fix; your own unless given
    #[arg(long)]
    trust: Vec<String>,
}

fn run(command: Command) -> Result<ExitCode> {
    match command {
        Command::Key => keys::show(),
        Command::Forge(args) => forge::forge(&args),
        Command::Show { file } => forge::show(&file),
        Command::Roll { wanted, soak, wake, unrehearsed, undo_all } => {
            fleet::roll(&wanted, undo_all, &manner(soak, wake, unrehearsed))
        }
        Command::Serve { wanted, listen, soak, wake, unrehearsed } => {
            serve::serve(&wanted, listen, manner(soak, wake, unrehearsed))
        }
        Command::Rehearse { wanted, on, soak } => fleet::rehearse(&wanted, &on, Duration::from_millis(soak)),
        Command::Bake { wanted, points, soak } => fleet::bake(&wanted, &points, Duration::from_millis(soak)),
        Command::Status { wanted } => fleet::status(&wanted),
    }
}

fn manner(soak: u64, wake: bool, unrehearsed: bool) -> Manner {
    Manner {
        halt: Halt::default(),
        go: if wake { Go::Wake } else { Go::Tell },
        soak: Duration::from_millis(soak),
        tried: (!unrehearsed).then(Tried::default),
        leave: None,
    }
}

fn main() -> ExitCode {
    run(Cli::parse().command).unwrap_or_else(|error| {
        eprintln!("hotfix: {error:#}");
        ExitCode::from(2)
    })
}
