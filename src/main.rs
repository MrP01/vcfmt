use clap::{Parser, Subcommand};
use std::io::{BufRead, IsTerminal, Write};

mod check;
mod rules;
mod utils;
mod vcard;

#[derive(Subcommand)]
enum Commands {
  /// Lint the vCards in the directory
  Check {
    /// Apply fixes (asks before guessing country codes)
    #[arg(long)]
    fix: bool,
    /// Region assumed for numbers without country code (ISO 3166 code)
    #[arg(long, default_value = "AT")]
    region: String,
  },
}

#[derive(Parser)]
#[command(arg_required_else_help = true)]
struct Cli {
  #[arg(short, long, default_value = ".")]
  directory: String,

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
  let directory = std::fs::canonicalize(&args.directory)?;
  match args.command {
    Commands::Check { fix, region } => {
      let region = region.to_uppercase().parse().map_err(|_| anyhow::anyhow!("unknown region {region:?}"))?;
      Ok(check::run(&directory, fix, region, &mut terminal_confirm())? == 0)
    }
  }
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
