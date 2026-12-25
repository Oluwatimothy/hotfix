//! `hotfix`: fixes the kernels of a virtax cluster's machines without restarting one.

mod fleet;
mod forge;
mod keys;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

/// Fixes the kernels of a virtax cluster's machines without restarting one.
#[derive(Parser)]
#[command(version, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Make the key that fixes are signed with
    Key,
    /// Make a fix out of changes to Linux, or say why it cannot be one
    Forge(ForgeArgs),
    /// Show what a fix changes
    Show {
        /// The fix's file
        file: PathBuf,
    },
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
    },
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
        Command::Key => keys::make(),
        Command::Forge(args) => forge::forge(&args),
        Command::Show { file } => forge::show(&file),
        Command::Roll { wanted, soak, wake } => fleet::roll(&wanted, wake, std::time::Duration::from_millis(soak)),
        Command::Status { wanted } => fleet::status(&wanted),
    }
}

fn main() -> ExitCode {
    run(Cli::parse().command).unwrap_or_else(|error| {
        eprintln!("hotfix: {error:#}");
        ExitCode::from(2)
    })
}
