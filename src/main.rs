use clap::{Parser, Subcommand};
use rayon::iter::{IntoParallelRefMutIterator, ParallelIterator};

use crate::{
  checker::VCardDirectoryChecker,
  rules::{PerContactRule, file_structure::PhoneFormatRule},
};
mod checker;
mod rules;
mod utils;

#[derive(Subcommand)]
enum Commands {
  Check {
    #[arg(long, default_value = "false")]
    fix: bool,
  },
}

#[derive(Parser)]
#[command(arg_required_else_help = true)]
struct Cli {
  #[arg(short, long, default_value = ".")]
  directory: String,

  #[command(subcommand)]
  command: Option<Commands>,
}

fn run() -> anyhow::Result<()> {
  let args = Cli::parse();
  let directory = std::fs::canonicalize(args.directory)?;
  log::info!("Welcome! Using {} as directory", directory.to_str().unwrap());
  match &args.command {
    Some(Commands::Check { fix }) => {
      if *fix {
        log::info!("Running check with fix mode on");
      }
      let mut checker = VCardDirectoryChecker::new(directory);
      checker.load()?;
      checker.files.par_iter_mut().for_each(|(filename, contact)| {
        let mut changed = false;
        match PhoneFormatRule::apply(&checker.path, filename, contact, *fix) {
          Ok(change_made) => changed |= change_made,
          Err(e) => log::error!("Encountered error {e} on {filename}"),
        };
        if changed {
          std::fs::write(checker.path.join(filename), vobject::write_component(contact)).expect("Write");
        }
      });
    }
    None => {
      log::error!("Please enter a command! :)");
    }
  };
  Ok(())
}

fn main() {
  utils::setup_logging();
  match run() {
    Ok(()) => {}
    Err(err) => {
      log::error!("{}", err);
      std::process::exit(1);
    }
  }
}
