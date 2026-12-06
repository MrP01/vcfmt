use clap::{Parser, Subcommand};
use std::io::{BufRead, IsTerminal, Write};

mod check;
mod rules;
mod sync;
mod utils;
mod vcard;

#[derive(Subcommand)]
enum Commands {
  /// Lint the vCards in the directory
  Check {
    /// Apply fixes (asks before guessing country codes)
    #[arg(long)]
    fix: bool,
  },
  /// Fetch server changes into the directory (formatted, named after the contact)
  Pull {
    /// Resolve conflicts (changed on both sides) in favour of one side instead of skipping them
    #[arg(long)]
    prefer: Option<sync::Prefer>,
  },
  /// Upload local changes (edits, new cards, deletions) to the server
  Push,
  /// Pull, then push
  Sync {
    #[arg(long)]
    prefer: Option<sync::Prefer>,
  },
}

#[derive(Parser)]
#[command(arg_required_else_help = true)]
struct Cli {
  /// vCard directory [default: `directory` from ~/.config/vcfmt/config.toml for pull/push/sync, else .]
  #[arg(short, long)]
  directory: Option<String>,

  /// Region assumed for numbers without country code (ISO 3166 code)
  #[arg(long, global = true, default_value = "AT")]
  region: String,

  #[command(subcommand)]
  command: Commands,
}

/// Interactive y/N/a/q prompt; never says yes when stdin is not a terminal.
fn terminal_confirm() -> impl FnMut(&str) -> bool {
  let interactive = std::io::stdin().is_terminal();
  let (mut all, mut quit) = (false, false);
  move |question| {
    if !interactive || quit {
      return false;
    }
    if all {
      return true;
    }
    print!("{question} [y/N/a=all/q=quit] ");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).ok();
    match line.trim() {
      "y" | "Y" => true,
      "a" | "A" => {
        all = true;
        true
      }
      "q" | "Q" => {
        quit = true;
        false
      }
      _ => false,
    }
  }
}

fn run() -> anyhow::Result<bool> {
  let args = Cli::parse();
  let region = args.region.to_uppercase().parse().map_err(|_| anyhow::anyhow!("unknown region {:?}", args.region))?;
  if let Commands::Check { fix } = args.command {
    let directory = std::fs::canonicalize(args.directory.as_deref().unwrap_or("."))?;
    return Ok(check::run(&directory, fix, region, &mut terminal_confirm())? == 0);
  }
  let config = sync::Config::load()?;
  let directory = match args.directory {
    Some(d) => d.into(),
    None => config.directory()?,
  };
  std::fs::create_dir_all(&directory)?;
  let dav = sync::Dav::new(&config)?;
  let mut status = sync::Status::load(&directory)?;
  let problems = match args.command {
    Commands::Pull { prefer } => sync::pull(&dav, &directory, &mut status, prefer, region)?,
    Commands::Push => sync::push(&dav, &directory, &mut status)?,
    Commands::Sync { prefer } => {
      sync::pull(&dav, &directory, &mut status, prefer, region)? + sync::push(&dav, &directory, &mut status)?
    }
    Commands::Check { .. } => unreachable!(),
  };
  Ok(problems == 0)
}

fn main() {
  utils::setup_logging();
  match run() {
    Ok(true) => {}
    Ok(false) => std::process::exit(1),
    Err(err) => {
      log::error!("{err:#}");
      std::process::exit(2);
    }
  }
}
