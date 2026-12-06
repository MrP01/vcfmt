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
    /// Rules to run (default: all)
    #[arg(value_enum)]
    rules: Vec<rules::Rule>,
    /// Apply fixes (asks before guessing country codes)
    #[arg(long)]
    fix: bool,
  },
  /// Set up the CardDAV server, credentials and local directory
  Login,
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

/// Read one line from stdin; empty input takes the default.
fn ask(question: &str, default: Option<&str>) -> anyhow::Result<String> {
  match default {
    Some(d) => print!("{question} [{d}]: "),
    None => print!("{question}: "),
  }
  std::io::stdout().flush()?;
  let mut line = String::new();
  if std::io::stdin().lock().read_line(&mut line)? == 0 {
    anyhow::bail!("no input for {question:?}");
  }
  match (line.trim(), default) {
    ("", Some(d)) => Ok(d.to_string()),
    ("", None) => anyhow::bail!("{question} is required"),
    (v, _) => Ok(v.to_string()),
  }
}

fn ask_password() -> anyhow::Result<String> {
  let tty = std::io::stdin().is_terminal();
  print!("Password (an app password is recommended): ");
  std::io::stdout().flush()?;
  let stty = |arg| {
    tty
      && std::process::Command::new("stty")
        .arg(arg)
        .status()
        .is_ok_and(|s| s.success())
  };
  stty("-echo");
  let mut line = String::new();
  let read = std::io::stdin().lock().read_line(&mut line);
  if stty("echo") {
    println!();
  }
  read?;
  Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn login() -> anyhow::Result<()> {
  let old = sync::Config::load().ok();
  let url = ask("Server or address book URL", old.as_ref().map(|c| c.url.as_str()))?;
  let username = ask("Username", old.as_ref().map(|c| c.username.as_str()))?;
  let password = ask_password()?;
  let dav = sync::Dav::new(&url, &username, &password)?;
  let books = dav.discover()?;
  let label = |(name, href): &(String, String)| {
    if name.is_empty() {
      href.clone()
    } else {
      format!("{name} ({href})")
    }
  };
  let href = match books.as_slice() {
    [] => anyhow::bail!("logged in, but found no address books"),
    [one] => {
      println!("Found address book {}", label(one));
      one.1.clone()
    }
    _ => {
      for (i, b) in books.iter().enumerate() {
        println!("  {}) {}", i + 1, label(b));
      }
      let pick: usize = ask("Address book", Some("1"))?.parse()?;
      books
        .get(pick.wrapping_sub(1))
        .ok_or_else(|| anyhow::anyhow!("no address book {pick}"))?
        .1
        .clone()
    }
  };
  let directory = ask("Local directory", Some(old.as_ref().map_or("~/contacts", |c| c.directory.as_str())))?;
  let config = sync::Config {
    url: dav.url(&href),
    username,
    password: Some(password),
    password_command: None,
    directory,
  };
  let path = config.save()?;
  println!("Saved {}. Run `vcfmt pull` to fetch your contacts.", path.display());
  Ok(())
}

fn run() -> anyhow::Result<bool> {
  let args = Cli::parse();
  let region = args
    .region
    .to_uppercase()
    .parse()
    .map_err(|_| anyhow::anyhow!("unknown region {:?}", args.region))?;
  if let Commands::Check { rules, fix } = args.command {
    let directory = std::fs::canonicalize(args.directory.as_deref().unwrap_or("."))?;
    let rules = if rules.is_empty() {
      rules::Rule::all().to_vec()
    } else {
      rules
    };
    return Ok(check::run(&directory, &rules, fix, region, &mut terminal_confirm())? == 0);
  }
  if let Commands::Login = args.command {
    login()?;
    return Ok(true);
  }
  let config = sync::Config::load()?;
  let directory = match args.directory {
    Some(d) => d.into(),
    None => config.directory()?,
  };
  std::fs::create_dir_all(&directory)?;
  let dav = sync::Dav::from_config(&config)?;
  let mut status = sync::Status::load(&directory)?;
  let problems = match args.command {
    Commands::Pull { prefer } => sync::pull(&dav, &directory, &mut status, prefer, region)?,
    Commands::Push => sync::push(&dav, &directory, &mut status)?,
    Commands::Sync { prefer } => {
      sync::pull(&dav, &directory, &mut status, prefer, region)? + sync::push(&dav, &directory, &mut status)?
    }
    Commands::Check { .. } | Commands::Login => unreachable!(),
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
