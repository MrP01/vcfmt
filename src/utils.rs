fn get_log_level() -> log::LevelFilter {
  let log_level_str = std::env::var("LOG_LEVEL").unwrap_or_else(|_| String::from("Info"));
  let log_level = match log_level_str.to_lowercase().as_str() {
    "error" => simplelog::LevelFilter::Error,
    "warn" => simplelog::LevelFilter::Warn,
    "info" => simplelog::LevelFilter::Info,
    "debug" => simplelog::LevelFilter::Debug,
    "trace" => simplelog::LevelFilter::Trace,
    _ => {
      eprintln!("Invalid log level in LOG_LEVEL environment variable. Defaulting to Info.");
      simplelog::LevelFilter::Info
    }
  };
  log_level
}

pub fn setup_logging() {
  simplelog::CombinedLogger::init(vec![
    simplelog::TermLogger::new(
      get_log_level(),
      simplelog::Config::default(),
      simplelog::TerminalMode::Stdout,
      simplelog::ColorChoice::Auto,
    ),
    // simplelog::WriteLogger::new(
    //   get_log_level(),
    //   simplelog::Config::default(),
    //   std::fs::File::create("sliced.log").unwrap(),
    // ),
  ])
  .unwrap();
}
