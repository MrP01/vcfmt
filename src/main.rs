use clap::{Parser, Subcommand};
use std::io::{BufRead, IsTerminal, Write};

mod check;
mod ical;
mod rules;
mod sync;
mod utils;
mod vcard;

#[derive(Subcommand)]
enum Commands {
  /// Lint the vCards in the directory and the calendar files (.ics) below it
  Check {
    /// Rules to run (default: all)
    #[arg(value_enum)]
    rules: Vec<rules::Rule>,
    /// Apply fixes (asks before guessing country codes)
    #[arg(long)]
    fix: bool,
  },
  /// Set up the CardDAV/CalDAV server, credentials, address book, calendars and local directories
  Login,
  /// Fetch server changes into the directories (formatted, named after the contact or event)
  Pull {
    /// Resolve conflicts (changed on both sides) in favour of one side instead of skipping them
    #[arg(long)]
    prefer: Option<sync::Prefer>,
  },
  /// Upload local changes (edits, new cards and events, deletions) to the server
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
  /// vCard directory [default: .]. For pull/push/sync: sync only the address book, into this directory
  /// instead of the one in ~/.config/vcfmt/config.toml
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
  let stty = |arg| tty && std::process::Command::new("stty").arg(arg).status().is_ok_and(|s| s.success());
  stty("-echo");
  let mut line = String::new();
  let read = std::io::stdin().lock().read_line(&mut line);
  if stty("echo") {
    println!();
  }
  read?;
  Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Parse "1 3", "all" or "none" into indices of `n` choices.
fn pick_many(answer: &str, n: usize) -> anyhow::Result<Vec<usize>> {
  match answer {
    "all" => Ok((0..n).collect()),
    "none" => Ok(vec![]),
    _ => answer
      .split([' ', ','])
      .filter(|w| !w.is_empty())
      .map(|w| w.parse::<usize>().ok().filter(|i| (1..=n).contains(i)).map(|i| i - 1))
      .map(|i| i.ok_or_else(|| anyhow::anyhow!("pick numbers from 1 to {n}, `all` or `none`")))
      .collect(),
  }
}

fn login() -> anyhow::Result<()> {
  let old = sync::Config::load().ok();
  let old_url = old.as_ref().and_then(|c| c.url.clone().or_else(|| c.calendars.first().map(|k| k.url.clone())));
  let url = ask("Server, address book or calendar URL", old_url.as_deref())?;
  let username = ask("Username", old.as_ref().map(|c| c.username.as_str()))?;
  let password = ask_password()?;
  let dav = sync::Dav::new(&url, &username, &password)?;
  let found = dav.discover()?;
  let label = |(_, name, href): &&(sync::Kind, String, String)| {
    if name.is_empty() { href.clone() } else { format!("{name} ({href})") }
  };
  let books: Vec<_> = found.iter().filter(|f| f.0 == sync::Kind::Contacts).collect();
  let cals: Vec<_> = found.iter().filter(|f| f.0 == sync::Kind::Calendar).collect();
  let book = match books.as_slice() {
    [] => None,
    [one] => {
      println!("Found address book {}", label(one));
      Some(one)
    }
    _ => {
      for (i, b) in books.iter().enumerate() {
        println!("  {}) {}", i + 1, label(b));
      }
      let pick: usize = ask("Address book", Some("1"))?.parse()?;
      Some(books.get(pick.wrapping_sub(1)).ok_or_else(|| anyhow::anyhow!("no address book {pick}"))?)
    }
  };
  let directory = match book {
    Some(_) => {
      let default = old.as_ref().and_then(|c| c.directory.as_deref()).unwrap_or("~/contacts");
      Some(ask("Local directory", Some(default))?)
    }
    None => None,
  };

  let mut calendars: Vec<sync::Calendar> = vec![];
  if !cals.is_empty() {
    println!("Calendars:");
    for (i, c) in cals.iter().enumerate() {
      println!("  {}) {}", i + 1, label(c));
    }
    let picks = pick_many(&ask("Calendars to sync (numbers, `all` or `none`)", Some("all"))?, cals.len())?;
    if !picks.is_empty() {
      let parent = ask("Local directory for calendars, one subdirectory each", Some("~/calendars"))?;
      for i in picks {
        let (_, name, href) = cals[i];
        let base = rules::sanitize_filename(name);
        let base =
          if base.is_empty() { href.trim_end_matches('/').rsplit('/').next().unwrap_or("calendar") } else { &base };
        // Two calendars in one directory would delete each other's events.
        let mut directory = format!("{}/{base}", parent.trim_end_matches('/'));
        while calendars.iter().any(|c| c.directory == directory) {
          directory.push_str("-2");
        }
        calendars.push(sync::Calendar { url: dav.url(href), directory });
      }
    }
  }
  if book.is_none() && calendars.is_empty() {
    anyhow::bail!("logged in, but found no address books or calendars to sync");
  }
  let config = sync::Config {
    url: book.map(|b| dav.url(&b.2)),
    username,
    password: Some(password),
    password_command: None,
    directory,
    calendars,
  };
  let path = config.save()?;
  println!("Saved {}. Run `vcfmt pull` to fetch your contacts and calendars.", path.display());
  Ok(())
}

fn run() -> anyhow::Result<bool> {
  let args = Cli::parse();
  let region = args.region.to_uppercase().parse().map_err(|_| anyhow::anyhow!("unknown region {:?}", args.region))?;
  if let Commands::Check { rules, fix } = args.command {
    let directory = std::fs::canonicalize(args.directory.as_deref().unwrap_or("."))?;
    let rules = if rules.is_empty() { rules::Rule::all().to_vec() } else { rules };
    return Ok(check::run(&directory, &rules, fix, region, &mut terminal_confirm())? == 0);
  }
  if let Commands::Login = args.command {
    login()?;
    return Ok(true);
  }
  let config = sync::Config::load()?;
  let mut collections = config.collections()?;
  if let Some(d) = args.directory {
    collections.retain(|c| c.0 == sync::Kind::Contacts);
    for c in &mut collections {
      c.2 = d.clone().into();
    }
  }
  if collections.is_empty() {
    anyhow::bail!("nothing to sync: no address book or calendars configured (run `vcfmt login`)");
  }
  let password = config.password()?;
  let mut problems = 0;
  for (kind, url, directory) in collections {
    log::info!("{}:", directory.display());
    std::fs::create_dir_all(&directory)?;
    let dav = sync::Dav::new(&url, &config.username, &password)?;
    let mut status = sync::Status::load(&directory)?;
    problems += match args.command {
      Commands::Pull { prefer } => sync::pull(kind, &dav, &directory, &mut status, prefer, region)?,
      Commands::Push => sync::push(kind, &dav, &directory, &mut status)?,
      Commands::Sync { prefer } => {
        sync::pull(kind, &dav, &directory, &mut status, prefer, region)?
          + sync::push(kind, &dav, &directory, &mut status)?
      }
      Commands::Check { .. } | Commands::Login => unreachable!(),
    };
  }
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
