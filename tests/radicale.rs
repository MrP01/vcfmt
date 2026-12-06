//! End-to-end sync test against a throwaway Radicale server (needs `uv` and network for the first run).
//! Run with: cargo test -- --ignored
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

struct Server {
  child: Child,
  url: String,
  root: PathBuf,
}

impl Drop for Server {
  fn drop(&mut self) {
    // uvx spawns python as a child, so kill the whole process group
    let _ = Command::new("kill").arg("--").arg(format!("-{}", self.child.id())).status();
    let _ = self.child.wait();
    let _ = std::fs::remove_dir_all(&self.root);
  }
}

fn start() -> Server {
  let root = std::env::temp_dir().join(format!("vcfmt-radicale-{}", std::process::id()));
  let _ = std::fs::remove_dir_all(&root);
  std::fs::create_dir_all(root.join("cfg/vcfmt")).unwrap();
  let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
  let r = root.display();
  std::fs::write(root.join("users"), "test:secret\n").unwrap();
  std::fs::write(
    root.join("radicale.cfg"),
    format!(
      "[server]\nhosts = 127.0.0.1:{port}\n[auth]\ntype = htpasswd\nhtpasswd_filename = {r}/users\nhtpasswd_encryption = plain\n[storage]\nfilesystem_folder = {r}/data\n"
    ),
  )
  .unwrap();
  let url = format!("http://127.0.0.1:{port}/test/contacts/");
  let child = Command::new("uvx")
    .args(["radicale", "--config"])
    .arg(root.join("radicale.cfg"))
    .process_group(0)
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .spawn()
    .expect("uvx not found");
  let server = Server { child, url, root };
  for _ in 0..120 {
    if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
      let mkcol = r#"<?xml version="1.0"?><mkcol xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav"><set><prop><resourcetype><collection/><C:addressbook/></resourcetype></prop></set></mkcol>"#;
      assert_eq!(http(&server, "MKCOL", "", mkcol), 201);
      return server;
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
  }
  panic!("radicale did not start");
}

fn http(s: &Server, method: &str, name: &str, body: &str) -> u16 {
  http_at(&format!("{}{name}", s.url), method, body)
}

fn http_at(url: &str, method: &str, body: &str) -> u16 {
  let agent: ureq::Agent =
    ureq::Agent::config_builder().http_status_as_error(false).allow_non_standard_methods(true).build().into();
  let content_type = match method {
    "PUT" if url.ends_with(".ics") => "text/calendar",
    "PUT" => "text/vcard",
    _ => "application/xml",
  };
  let req = ureq::http::Request::builder()
    .method(method)
    .uri(url)
    .header("Authorization", "Basic dGVzdDpzZWNyZXQ=") // test:secret
    .header("Content-Type", content_type)
    .body(body.to_string())
    .unwrap();
  agent.run(req).unwrap().status().as_u16()
}

fn put(s: &Server, name: &str, props: &str) {
  let card = format!("BEGIN:VCARD\r\nVERSION:3.0\r\n{}\r\nEND:VCARD\r\n", props.replace('\n', "\r\n"));
  assert!(http(s, "PUT", name, &card) < 300);
}

fn server_get(s: &Server, name: &str) -> String {
  get_at(&format!("{}{name}", s.url))
}

fn get_at(url: &str) -> String {
  let agent = ureq::agent();
  let mut resp = agent.get(url).header("Authorization", "Basic dGVzdDpzZWNyZXQ=").call().unwrap();
  resp.body_mut().read_to_string().unwrap()
}

fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
  for e in std::fs::read_dir(dir).unwrap() {
    let e = e.unwrap();
    let name = e.file_name().into_string().unwrap();
    if e.file_type().unwrap().is_dir() && !name.starts_with('.') {
      walk(&e.path(), &format!("{prefix}{name}/"), out);
    } else if name.ends_with(".ics") {
      out.push(format!("{prefix}{name}"));
    }
  }
}

fn ics_files(dir: &Path) -> Vec<String> {
  let mut v = vec![];
  walk(dir, "", &mut v);
  v.sort();
  v
}

/// Run vcfmt, return (exit code, stdout).
fn vcfmt(s: &Server, args: &[&str]) -> (i32, String) {
  vcfmt_with_input(s, args, "")
}

fn vcfmt_with_input(s: &Server, args: &[&str], input: &str) -> (i32, String) {
  use std::io::Write;
  let mut child = Command::new(env!("CARGO_BIN_EXE_vcfmt"))
    .args(args)
    .env("XDG_CONFIG_HOME", s.root.join("cfg"))
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .spawn()
    .unwrap();
  child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
  let out = child.wait_with_output().unwrap();
  let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
  eprintln!("$ vcfmt {}\n{stdout}", args.join(" "));
  (out.status.code().unwrap(), stdout)
}

fn local(s: &Server) -> PathBuf {
  s.root.join("local")
}

fn files(dir: &Path) -> Vec<String> {
  let mut v: Vec<_> = std::fs::read_dir(dir)
    .unwrap()
    .map(|e| e.unwrap().file_name().into_string().unwrap())
    .filter(|f| f.ends_with(".vcf"))
    .collect();
  v.sort();
  v
}

#[test]
#[ignore = "starts a Radicale server via uvx"]
fn sync_against_radicale() {
  let s = start();

  // a calendar next to the address book
  let root_url = s.url.trim_end_matches("test/contacts/").to_string();
  let cal_url = format!("{root_url}test/personal/");
  let mkcol = r#"<?xml version="1.0"?><mkcol xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><set><prop><resourcetype><collection/><C:calendar/></resourcetype><displayname>Personal</displayname></prop></set></mkcol>"#;
  assert_eq!(http_at(&cal_url, "MKCOL", mkcol), 201);

  // login from the bare server URL: wrong password fails, discovery finds the address book and the calendar
  let local_dir = local(&s).display().to_string();
  let cal_parent = s.root.join("calendars");
  let (code, out) = vcfmt_with_input(&s, &["login"], &format!("{root_url}\ntest\nwrong\n"));
  assert_eq!(code, 2, "{out}");
  let input = format!("{root_url}\ntest\nsecret\n{local_dir}\n\n{}\n", cal_parent.display());
  let (code, out) = vcfmt_with_input(&s, &["login"], &input);
  assert_eq!(code, 0, "{out}");
  assert!(out.contains("Found address book") && out.contains("1) Personal (/test/personal/)"), "{out}");
  let config_path = s.root.join("cfg/vcfmt/config.toml");
  let config = std::fs::read_to_string(&config_path).unwrap();
  assert!(config.contains(&format!("url = \"{}\"", s.url)), "{config}");
  assert!(config.contains(&format!("url = \"{cal_url}\"")), "{config}");
  use std::os::unix::fs::PermissionsExt;
  assert_eq!(std::fs::metadata(&config_path).unwrap().permissions().mode() & 0o777, 0o600);

  put(&s, "a1.vcf", "FN:Jane Doe\nUID:a1\nTEL;TYPE=CELL:+436641234567\nEMAIL: Jane@Example.COM");
  put(&s, "b2.vcf", "UID:b2\nFN:Max Mustermann\nN:Mustermann;Max;;;");

  // initial pull: named files, formatted; formatting goes back up on push
  let (code, out) = vcfmt(&s, &["pull"]);
  assert_eq!(code, 0);
  assert!(out.contains("added Jane-Doe.vcf") && out.contains("added Max-Mustermann.vcf"));
  assert_eq!(files(&local(&s)), ["Jane-Doe.vcf", "Max-Mustermann.vcf"]);
  let (_, out) = vcfmt(&s, &["push"]);
  assert!(out.contains("uploaded Jane-Doe.vcf"), "reformatted card is pushed");
  assert!(server_get(&s, "a1.vcf").contains("TEL;TYPE=CELL:+43 664 1234567"));
  let (_, out) = vcfmt(&s, &["pull"]);
  assert!(out.contains("0 changed and 0 deleted"), "own upload is not pulled again");

  // server-side edits: changed fields and renames are reported
  put(&s, "b2.vcf", "UID:b2\nFN:Max Muster\nN:Muster;Max;;;\nNOTE:renamed");
  let (_, out) = vcfmt(&s, &["pull"]);
  assert!(out.contains("renamed Max-Mustermann.vcf -> Max-Muster.vcf: FN, N, NOTE"), "{out}");

  // local edit, new card and deletion are pushed
  let jane = local(&s).join("Jane-Doe.vcf");
  std::fs::write(&jane, std::fs::read_to_string(&jane).unwrap().replace("END:VCARD", "NOTE:local edit\r\nEND:VCARD"))
    .unwrap();
  std::fs::write(
    local(&s).join("New-Person.vcf"),
    "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:c3\r\nFN:New Person\r\nEND:VCARD\r\n",
  )
  .unwrap();
  std::fs::remove_file(local(&s).join("Max-Muster.vcf")).unwrap();
  let (code, out) = vcfmt(&s, &["sync"]);
  assert_eq!(code, 0, "{out}");
  assert!(out.contains("uploaded Jane-Doe.vcf") && out.contains("uploaded New-Person.vcf (new)"), "{out}");
  assert!(out.contains("deleted on server: /test/contacts/b2.vcf"), "{out}");
  assert!(server_get(&s, "a1.vcf").contains("NOTE:local edit"));
  assert!(server_get(&s, "c3.vcf").contains("FN:New Person"));

  // edited on both sides: conflict, exit 1, nothing overwritten; --prefer server resolves
  put(&s, "a1.vcf", "UID:a1\nFN:Jane Doe\nNOTE:server edit");
  std::fs::write(&jane, std::fs::read_to_string(&jane).unwrap().replace("local edit", "second local edit")).unwrap();
  let (code, out) = vcfmt(&s, &["sync"]);
  assert_eq!(code, 1);
  assert!(out.contains("conflict: Jane-Doe.vcf"), "{out}");
  assert!(std::fs::read_to_string(&jane).unwrap().contains("second local edit"));
  let (code, out) = vcfmt(&s, &["pull", "--prefer", "server"]);
  assert_eq!(code, 0, "{out}");
  assert!(out.contains("updated Jane-Doe.vcf: EMAIL, NOTE, TEL"), "{out}");

  // server deletion removes the local file
  assert!(http(&s, "DELETE", "c3.vcf", "") < 300);
  let (_, out) = vcfmt(&s, &["pull"]);
  assert!(out.contains("deleted New-Person.vcf"), "{out}");
  assert_eq!(files(&local(&s)), ["Jane-Doe.vcf"]);

  // calendars: events land in <year>/<date>-<summary>.ics, follow reschedules, and local edits go up
  let cal_dir = cal_parent.join("Personal");
  let event = |uid: &str, start: &str, summary: &str| {
    format!(
      "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:test\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20261201T000000Z\r\nDTSTART;VALUE=DATE:{start}\r\nSUMMARY:{summary}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
  };
  assert!(http_at(&format!("{cal_url}x1.ics"), "PUT", &event("x1", "20261224", "Christmas Eve")) < 300);
  let (code, out) = vcfmt(&s, &["pull"]);
  assert_eq!(code, 0, "{out}");
  assert_eq!(ics_files(&cal_dir), ["2026/2026-12-24-Christmas-Eve.ics"]);
  let (_, out) = vcfmt(&s, &["push"]);
  assert!(!out.contains("uploaded"), "formatting alone is not pushed: {out}");

  assert!(http_at(&format!("{cal_url}x1.ics"), "PUT", &event("x1", "20270106", "Epiphany")) < 300);
  let (_, out) = vcfmt(&s, &["pull"]);
  assert!(out.contains("renamed 2026/2026-12-24-Christmas-Eve.ics -> 2027/2027-01-06-Epiphany.ics"), "{out}");
  assert_eq!(ics_files(&cal_dir), ["2027/2027-01-06-Epiphany.ics"]);

  let epiphany = cal_dir.join("2027/2027-01-06-Epiphany.ics");
  std::fs::write(&epiphany, std::fs::read_to_string(&epiphany).unwrap().replace("Epiphany", "Three Kings")).unwrap();
  std::fs::create_dir_all(cal_dir.join("undated")).unwrap();
  std::fs::write(
    cal_dir.join("undated/Taxes.ics"),
    "BEGIN:VCALENDAR\nVERSION:2.0\nPRODID:test\nBEGIN:VTODO\nUID:t1\nDTSTAMP:20261201T000000Z\nSUMMARY:Taxes\nEND:VTODO\nEND:VCALENDAR\n",
  )
  .unwrap();
  let (code, out) = vcfmt(&s, &["sync"]);
  assert_eq!(code, 0, "{out}");
  assert!(get_at(&format!("{cal_url}x1.ics")).contains("SUMMARY:Three Kings"));
  assert!(get_at(&format!("{cal_url}t1.ics")).contains("SUMMARY:Taxes"));
  // a local edit keeps the file name until `check --fix` renames it; the rename alone uploads nothing,
  // the reformatted hand-written task does go up
  let cal_arg = cal_dir.display().to_string();
  let (code, out) = vcfmt(&s, &["-d", &cal_arg, "check", "--fix"]);
  assert_eq!(code, 0, "{out}");
  assert_eq!(ics_files(&cal_dir), ["2027/2027-01-06-Three-Kings.ics", "undated/Taxes.ics"], "{out}");
  let (code, out) = vcfmt(&s, &["sync"]);
  assert_eq!(code, 0, "{out}");
  assert!(!out.contains("uploaded 2027") && !out.contains("deleted on server"), "{out}");
  assert!(out.contains("uploaded undated/Taxes.ics"), "reformatted by check: {out}");
}
