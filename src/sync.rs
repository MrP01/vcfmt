//! Two-way CardDAV sync, modelled on vdirsyncer, but local files are named after the contact.
//! State lives in `<dir>/.vcfmt/status.json`, keyed by UID; filenames are found by scanning.
use crate::check::{self, Entry};
use crate::rules;
use crate::vcard::{self, Prop};
use anyhow::{Context, anyhow, bail};
use base64::Engine;
use phonenumber::country;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Deserialize, Serialize)]
pub struct Config {
  /// Address book collection URL, e.g. https://cloud.example.com/remote.php/dav/addressbooks/users/me/contacts/
  pub url: String,
  pub username: String,
  /// Stored by `vcfmt login` (the file is chmod 600)
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub password: Option<String>,
  /// Alternative to `password`: shell command printing it, e.g. `pass show carddav`
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub password_command: Option<String>,
  pub directory: String,
}

impl Config {
  pub fn path() -> anyhow::Result<PathBuf> {
    let base = std::env::var("XDG_CONFIG_HOME")
      .map(PathBuf::from)
      .or_else(|_| home().map(|h| h.join(".config")))?;
    Ok(base.join("vcfmt/config.toml"))
  }

  pub fn load() -> anyhow::Result<Config> {
    let path = Self::path()?;
    let text =
      std::fs::read_to_string(&path).with_context(|| format!("reading {} (run `vcfmt login`)", path.display()))?;
    Ok(toml::from_str(&text)?)
  }

  /// Write the config readable only by the user, since it may contain the password.
  pub fn save(&self) -> anyhow::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = Self::path()?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    let mut f = std::fs::OpenOptions::new()
      .write(true)
      .create(true)
      .truncate(true)
      .mode(0o600)
      .open(&path)?;
    f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?; // also for a pre-existing file
    f.write_all(toml::to_string(self)?.as_bytes())?;
    Ok(path)
  }

  pub fn password(&self) -> anyhow::Result<String> {
    if let Some(p) = &self.password {
      return Ok(p.clone());
    }
    let cmd = self
      .password_command
      .as_ref()
      .ok_or_else(|| anyhow!("config has neither password nor password_command"))?;
    let out = std::process::Command::new("sh").arg("-c").arg(cmd).output()?;
    if !out.status.success() {
      bail!("password_command failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(
      String::from_utf8(out.stdout)?
        .trim_end_matches(['\r', '\n'])
        .to_string(),
    )
  }

  pub fn directory(&self) -> anyhow::Result<PathBuf> {
    Ok(match self.directory.strip_prefix("~/") {
      Some(rest) => home()?.join(rest),
      None => PathBuf::from(&self.directory),
    })
  }
}

fn home() -> anyhow::Result<PathBuf> {
  std::env::var("HOME")
    .map(PathBuf::from)
    .map_err(|_| anyhow!("HOME not set"))
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Item {
  pub href: String,
  pub etag: Option<String>,
  /// sha256 of the local file as of the last sync; a different hash means the user edited it.
  pub hash: String,
  /// Local file differs from the server (e.g. we reformatted it) and should be pushed.
  #[serde(default)]
  pub dirty: bool,
}

#[derive(Serialize, Deserialize, Default, Debug)]
pub struct Status {
  pub sync_token: Option<String>,
  pub items: BTreeMap<String, Item>,
}

impl Status {
  fn path(dir: &Path) -> PathBuf {
    dir.join(".vcfmt/status.json")
  }

  pub fn load(dir: &Path) -> anyhow::Result<Status> {
    match std::fs::read_to_string(Self::path(dir)) {
      Ok(s) => Ok(serde_json::from_str(&s)?),
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Status::default()),
      Err(e) => Err(e.into()),
    }
  }

  pub fn save(&self, dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir.join(".vcfmt"))?;
    check::write_atomic(&Self::path(dir), &serde_json::to_string_pretty(self)?)?;
    Ok(())
  }
}

pub fn sha(s: &str) -> String {
  Sha256::digest(s.as_bytes())
    .iter()
    .map(|b| format!("{b:02x}"))
    .collect()
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Prefer {
  Server,
  Local,
}

// ---------------------------------------------------------------- WebDAV

#[derive(Default, Debug, PartialEq)]
pub struct DavItem {
  pub href: String,
  pub etag: Option<String>,
  pub data: Option<String>,
  /// 404 in a sync-collection response: deleted on the server.
  pub gone: bool,
  // discovery
  pub principal: Option<String>,
  pub home: Option<String>,
  pub is_addressbook: bool,
  pub name: Option<String>,
}

/// Parse a WebDAV multistatus body into its responses and (for sync-collection) the new sync-token.
pub fn parse_multistatus(xml: &str) -> anyhow::Result<(Vec<DavItem>, Option<String>)> {
  use quick_xml::events::Event;
  let mut reader = quick_xml::Reader::from_str(xml);
  let (mut items, mut token) = (vec![], None);
  let (mut stack, mut text) = (Vec::<String>::new(), String::new());
  let mut cur = DavItem::default();
  let (mut prop_etag, mut prop_data, mut prop_ok) = (None, None, false);
  loop {
    match reader.read_event()? {
      Event::Start(e) => {
        stack.push(e.local_name().as_ref().to_string());
        text.clear();
      }
      Event::Empty(e)
        if e.local_name().as_ref() == "addressbook" && stack.last().is_some_and(|p| p == "resourcetype") =>
      {
        cur.is_addressbook = true
      }
      Event::Text(t) => text.push_str(&t),
      Event::GeneralRef(r) => text.push_str(&format!("&{};", &*r)),
      Event::CData(c) => text.push_str(&quick_xml::escape::partial_escape(&*c)),
      Event::End(_) => {
        let name = stack.pop().unwrap_or_default();
        let parent = stack.last().map(String::as_str).unwrap_or("");
        let value = quick_xml::escape::unescape(&text)?.into_owned();
        text.clear();
        match (parent, name.as_str()) {
          ("response", "href") => cur.href = value.trim().to_string(),
          ("response", "status") => cur.gone = value.contains(" 404"),
          ("propstat", "status") => prop_ok = value.contains(" 200"),
          ("prop", "getetag") => prop_etag = Some(value.trim().to_string()),
          ("prop", "address-data") => prop_data = Some(value),
          ("prop", "displayname") if !value.trim().is_empty() => cur.name = Some(value.trim().to_string()),
          ("current-user-principal", "href") => cur.principal = Some(value.trim().to_string()),
          ("addressbook-home-set", "href") => cur.home = Some(value.trim().to_string()),
          ("resourcetype", "addressbook") => cur.is_addressbook = true,
          ("response", "propstat") => {
            if prop_ok {
              cur.etag = prop_etag.take().or(cur.etag.take());
              cur.data = prop_data.take().or(cur.data.take());
            }
            (prop_etag, prop_data, prop_ok) = (None, None, false);
          }
          (_, "response") => items.push(std::mem::take(&mut cur)),
          ("multistatus", "sync-token") => token = Some(value.trim().to_string()),
          _ => {}
        }
      }
      Event::Eof => break,
      _ => {}
    }
  }
  Ok((items, token))
}

fn xml_escape(s: &str) -> String {
  quick_xml::escape::escape(s).into_owned()
}

pub struct Dav {
  agent: ureq::Agent,
  auth: String,
  origin: String,
  /// Collection path, e.g. `/remote.php/dav/addressbooks/users/me/contacts/`
  pub path: String,
}

impl Dav {
  pub fn from_config(config: &Config) -> anyhow::Result<Dav> {
    Dav::new(&config.url, &config.username, &config.password()?)
  }

  pub fn new(url: &str, username: &str, password: &str) -> anyhow::Result<Dav> {
    let auth = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
    let url = if url.ends_with('/') {
      url.to_string()
    } else {
      format!("{url}/")
    };
    let after_scheme = url.find("://").ok_or_else(|| anyhow!("url needs a scheme: {url}"))? + 3;
    let path_start = url[after_scheme..]
      .find('/')
      .map(|i| i + after_scheme)
      .unwrap_or(url.len());
    // ureq would turn a redirected PROPFIND into GET, so redirects are followed in `request`.
    let agent = ureq::Agent::config_builder()
      .http_status_as_error(false)
      .allow_non_standard_methods(true)
      .max_redirects(0)
      .build();
    Ok(Dav {
      agent: agent.into(),
      auth: format!("Basic {auth}"),
      origin: url[..path_start].to_string(),
      path: url[path_start..].to_string(),
    })
  }

  /// Returns (status, ETag header, body).
  fn request(
    &self,
    method: &str,
    href: &str,
    headers: &[(&str, &str)],
    body: String,
  ) -> anyhow::Result<(u16, Option<String>, String)> {
    let mut url = if href.starts_with("http") {
      href.to_string()
    } else {
      format!("{}{href}", self.origin)
    };
    let mut redirects = 0;
    let mut resp = loop {
      let mut req = ureq::http::Request::builder()
        .method(method)
        .uri(&url)
        .header("Authorization", &self.auth);
      for (k, v) in headers {
        req = req.header(*k, *v);
      }
      let resp = self
        .agent
        .run(req.body(body.clone())?)
        .with_context(|| format!("{method} {url}"))?;
      let location = resp.headers().get("location").and_then(|v| v.to_str().ok());
      match (resp.status().as_u16(), location) {
        (301 | 302 | 307 | 308, Some(loc)) if redirects < 5 => {
          url = if loc.starts_with("http") {
            loc.to_string()
          } else {
            format!("{}{loc}", self.origin)
          };
          redirects += 1;
        }
        _ => break resp,
      }
    };
    if resp.status() == 401 {
      bail!("{method} {url}: login failed (401 Unauthorized)");
    }
    let etag = resp
      .headers()
      .get("etag")
      .and_then(|v| v.to_str().ok())
      .map(String::from);
    let text = resp.body_mut().with_config().limit(u64::MAX).read_to_string()?;
    Ok((resp.status().as_u16(), etag, text))
  }

  fn xml(&self, method: &str, depth: &str, body: String) -> anyhow::Result<Option<(Vec<DavItem>, Option<String>)>> {
    let headers = [("Depth", depth), ("Content-Type", "application/xml; charset=utf-8")];
    let (status, _, text) = self.request(method, &self.path, &headers, body)?;
    if status != 207 {
      log::debug!("{method} returned {status}: {text}");
      return Ok(None);
    }
    let (items, token) = parse_multistatus(&text)?;
    let items = items.into_iter().filter(|i| !i.href.ends_with('/')).collect(); // drop the collection itself
    Ok(Some((items, token)))
  }

  /// PROPFIND returning all responses (including collections), empty on non-207.
  fn propfind(&self, href: &str, depth: &str, props: &str) -> anyhow::Result<Vec<DavItem>> {
    let body = format!(
      r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav"><d:prop>{props}</d:prop></d:propfind>"#
    );
    let headers = [("Depth", depth), ("Content-Type", "application/xml; charset=utf-8")];
    let (status, _, text) = self.request("PROPFIND", href, &headers, body)?;
    if status != 207 {
      log::debug!("PROPFIND {href} returned {status}");
      return Ok(vec![]);
    }
    Ok(parse_multistatus(&text)?.0)
  }

  /// CardDAV discovery (RFC 6764) from whatever URL the user typed: the address book itself,
  /// or the server root, via current-user-principal -> addressbook-home-set. Returns (name, href).
  pub fn discover(&self) -> anyhow::Result<Vec<(String, String)>> {
    let props = "<d:current-user-principal/><d:resourcetype/><d:displayname/>";
    for start in [self.path.as_str(), "/.well-known/carddav", "/remote.php/dav/"] {
      let Some(item) = self.propfind(start, "0", props)?.into_iter().next() else {
        continue;
      };
      if item.is_addressbook {
        return Ok(vec![(item.name.unwrap_or_default(), item.href)]);
      }
      let Some(principal) = item.principal else { continue };
      let home = self
        .propfind(&principal, "0", "<c:addressbook-home-set/>")?
        .into_iter()
        .find_map(|i| i.home);
      let Some(home) = home else { continue };
      let books = self.propfind(&home, "1", "<d:resourcetype/><d:displayname/>")?;
      return Ok(
        books
          .into_iter()
          .filter(|b| b.is_addressbook)
          .map(|b| (b.name.unwrap_or_default(), b.href))
          .collect(),
      );
    }
    bail!("no CardDAV service found at {}{}", self.origin, self.path)
  }

  pub fn url(&self, href: &str) -> String {
    format!("{}{href}", self.origin)
  }

  fn sync_collection(&self, token: &str) -> anyhow::Result<Option<(Vec<DavItem>, Option<String>)>> {
    self.xml(
      "REPORT",
      "0",
      format!(
        r#"<?xml version="1.0" encoding="utf-8"?><d:sync-collection xmlns:d="DAV:"><d:sync-token>{}</d:sync-token><d:sync-level>1</d:sync-level><d:prop><d:getetag/></d:prop></d:sync-collection>"#,
        xml_escape(token)
      ),
    )
  }

  /// What changed on the server: (items, new sync-token, whether the listing is complete).
  pub fn changes(&self, token: Option<&str>) -> anyhow::Result<(Vec<DavItem>, Option<String>, bool)> {
    if let Some(t) = token {
      if let Some((items, new)) = self.sync_collection(t)? {
        return Ok((items, new, false));
      }
      log::info!("Sync-token rejected, doing a full listing");
    }
    if let Some((items, new)) = self.sync_collection("")? {
      return Ok((items, new, true));
    }
    log::info!("Server does not support sync-collection, falling back to PROPFIND");
    let body =
      r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:getetag/></d:prop></d:propfind>"#;
    let (items, _) = self
      .xml("PROPFIND", "1", body.into())?
      .ok_or_else(|| anyhow!("PROPFIND on {} failed", self.path))?;
    Ok((items, None, true))
  }

  pub fn multiget(&self, hrefs: &[String]) -> anyhow::Result<Vec<DavItem>> {
    let mut out = vec![];
    for chunk in hrefs.chunks(100) {
      let hrefs: String = chunk
        .iter()
        .map(|h| format!("<d:href>{}</d:href>", xml_escape(h)))
        .collect();
      let body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><c:addressbook-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav"><d:prop><d:getetag/><c:address-data/></d:prop>{hrefs}</c:addressbook-multiget>"#
      );
      let (items, _) = self
        .xml("REPORT", "1", body)?
        .ok_or_else(|| anyhow!("addressbook-multiget failed"))?;
      out.extend(items.into_iter().filter(|i| i.data.is_some()));
    }
    Ok(out)
  }
}

// ---------------------------------------------------------------- pull

/// `Jane-Doe.vcf`, or `Jane-Doe-<uid>.vcf` if another contact already owns that name.
fn target_name(dir: &Path, card: &vcard::Card, uid: &str, current: Option<&str>) -> String {
  let base = rules::sanitize_filename(&card.full_name().unwrap_or_default());
  let base = if base.is_empty() { "unnamed".to_string() } else { base };
  let plain = format!("{base}.vcf");
  if current == Some(plain.as_str()) || !dir.join(&plain).exists() {
    return plain;
  }
  let short: String = uid
    .trim_start_matches("urn:uuid:")
    .chars()
    .filter(|c| c.is_alphanumeric())
    .take(8)
    .collect();
  format!("{base}-{short}.vcf")
}

fn local_index(dir: &Path) -> anyhow::Result<HashMap<String, Entry>> {
  let (entries, errors) = check::load(dir)?;
  for (file, err) in errors {
    log::warn!("{file}: cannot parse, ignored: {err}");
  }
  let mut map = HashMap::new();
  for e in entries {
    match e.card.uid().map(String::from) {
      Some(uid) => {
        if let Some(prev) = map.insert(uid, e) {
          log::warn!("{}: duplicate UID, ignored for sync (run check)", prev.filename);
        }
      }
      None => log::warn!("{}: no UID, ignored for sync (run check --fix)", e.filename),
    }
  }
  Ok(map)
}

/// Apply server changes to `dir`. Returns the number of conflicts left unresolved.
pub fn apply_pull(
  dir: &Path,
  status: &mut Status,
  fetched: Vec<DavItem>,
  deleted: Vec<String>,
  prefer: Option<Prefer>,
  region: country::Id,
) -> anyhow::Result<usize> {
  let locals = local_index(dir)?;
  let mut conflicts = 0;
  let edited = |uid: &str, item: Option<&Item>| match (locals.get(uid), item) {
    (Some(l), Some(i)) => sha(&l.original) != i.hash,
    (None, None) => false,
    _ => true, // new on both sides, or deleted locally
  };

  for (n, remote) in fetched.into_iter().enumerate() {
    let data = remote.data.unwrap_or_default();
    let mut card = match vcard::parse(&data) {
      Ok(c) => c,
      Err(e) => {
        log::error!("{}: cannot parse server card, skipped: {e}", remote.href);
        conflicts += 1;
        continue;
      }
    };
    let uid = match card.uid() {
      Some(u) => u.to_string(),
      None => {
        let base = remote
          .href
          .rsplit('/')
          .next()
          .unwrap_or(&remote.href)
          .trim_end_matches(".vcf")
          .to_string();
        card.props.push(Prop::new("UID", &base));
        base
      }
    };
    rules::check_card(&mut card, rules::Rule::all(), true, region, &mut |_| false);
    let formatted = vcard::format(&card);
    let local = locals.get(&uid);
    let item = status.items.get(&uid);

    if edited(&uid, item) && local.is_none_or(|l| l.original != formatted) {
      let what = local.map_or(format!("{uid} (deleted locally)"), |l| l.filename.clone());
      match prefer {
        None => {
          log::warn!("conflict: {what} changed locally and on the server, skipped (use --prefer server|local)");
          conflicts += 1;
          continue;
        }
        Some(Prefer::Local) => {
          // Keep local; adopt the new etag so the next push overwrites (or deletes) the server copy.
          let hash = item.map(|i| i.hash.clone()).unwrap_or_default();
          status.items.insert(
            uid,
            Item {
              href: remote.href,
              etag: remote.etag,
              hash,
              dirty: true,
            },
          );
          log::info!("conflict: {what}: kept local version");
          continue;
        }
        Some(Prefer::Server) => log::info!("conflict: {what}: taking server version"),
      }
    }

    let target = target_name(dir, &card, &uid, local.map(|l| l.filename.as_str()));
    match local {
      None => log::info!("added {target}"),
      Some(l) => {
        let fields = vcard::changed_fields(&l.card, &card).join(", ");
        if l.filename != target {
          log::info!(
            "renamed {} -> {target}{}",
            l.filename,
            if fields.is_empty() {
              String::new()
            } else {
              format!(": {fields}")
            }
          );
        } else if l.original != formatted {
          log::info!("updated {target}: {}", if fields.is_empty() { "formatting" } else { &fields });
        }
      }
    }
    if local.is_none_or(|l| l.original != formatted || l.filename != target) {
      check::write_atomic(&dir.join(&target), &formatted)?;
    }
    if let Some(l) = local.filter(|l| l.filename != target) {
      std::fs::remove_file(dir.join(&l.filename))?;
    }
    let dirty = formatted != data;
    status.items.insert(
      uid,
      Item {
        href: remote.href,
        etag: remote.etag,
        hash: sha(&formatted),
        dirty,
      },
    );
    if n % 100 == 99 {
      status.save(dir)?;
    }
  }

  for href in deleted {
    let Some(uid) = status
      .items
      .iter()
      .find(|(_, i)| i.href == href)
      .map(|(u, _)| u.clone())
    else {
      continue;
    };
    let local = locals.get(&uid);
    if local.is_some_and(|l| sha(&l.original) != status.items[&uid].hash) {
      let file = &local.unwrap().filename;
      match prefer {
        None => {
          log::warn!(
            "conflict: {file} was edited locally but deleted on the server, skipped (use --prefer server|local)"
          );
          conflicts += 1;
          continue;
        }
        Some(Prefer::Local) => {
          status.items.remove(&uid); // push will upload it as a new card
          log::info!("conflict: {file}: kept local version");
          continue;
        }
        Some(Prefer::Server) => {}
      }
    }
    if let Some(l) = local {
      std::fs::remove_file(dir.join(&l.filename))?;
      log::info!("deleted {}", l.filename);
    }
    status.items.remove(&uid);
  }
  Ok(conflicts)
}

pub fn pull(
  dav: &Dav,
  dir: &Path,
  status: &mut Status,
  prefer: Option<Prefer>,
  region: country::Id,
) -> anyhow::Result<usize> {
  let (items, token, complete) = dav.changes(status.sync_token.as_deref())?;
  let known: HashMap<&str, &Item> = status.items.values().map(|i| (i.href.as_str(), i)).collect();
  let mut deleted: Vec<String> = items.iter().filter(|i| i.gone).map(|i| i.href.clone()).collect();
  if complete {
    let present: Vec<&str> = items.iter().filter(|i| !i.gone).map(|i| i.href.as_str()).collect();
    deleted.extend(known.keys().filter(|h| !present.contains(h)).map(|h| h.to_string()));
  }
  let changed: Vec<String> = items
    .iter()
    .filter(|i| {
      !i.gone
        && known
          .get(i.href.as_str())
          .is_none_or(|k| i.etag.is_none() || k.etag != i.etag)
    })
    .map(|i| i.href.clone())
    .collect();
  log::info!("{} changed and {} deleted on the server", changed.len(), deleted.len());
  let fetched = if changed.is_empty() {
    vec![]
  } else {
    dav.multiget(&changed)?
  };
  let conflicts = apply_pull(dir, status, fetched, deleted, prefer, region)?;
  if conflicts == 0 {
    status.sync_token = token; // with skipped conflicts, keep the old token so they come up again
  }
  status.save(dir)?;
  Ok(conflicts)
}

// ---------------------------------------------------------------- push

#[derive(Debug, PartialEq)]
pub enum Action {
  Put {
    uid: String,
    file: String,
    href: String,
    etag: Option<String>,
    new: bool,
  },
  Delete {
    uid: String,
    href: String,
    etag: Option<String>,
  },
}

/// Local changes to send: edited/dirty/new cards, and cards whose file was deleted.
pub fn plan_push(dir: &Path, status: &Status, collection: &str) -> anyhow::Result<Vec<Action>> {
  let locals = local_index(dir)?;
  let mut actions = vec![];
  let mut uids: Vec<&String> = locals.keys().collect();
  uids.sort();
  for uid in uids {
    let l = &locals[uid];
    match status.items.get(uid) {
      None => {
        let safe = uid.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        let name = if safe {
          uid.clone()
        } else {
          uuid::Uuid::new_v4().to_string()
        };
        let href = format!("{collection}{name}.vcf");
        actions.push(Action::Put {
          uid: uid.clone(),
          file: l.filename.clone(),
          href,
          etag: None,
          new: true,
        });
      }
      Some(i) if i.dirty || sha(&l.original) != i.hash => {
        let (href, etag) = (i.href.clone(), i.etag.clone());
        actions.push(Action::Put {
          uid: uid.clone(),
          file: l.filename.clone(),
          href,
          etag,
          new: false,
        });
      }
      Some(_) => {}
    }
  }
  for (uid, i) in &status.items {
    if !locals.contains_key(uid) {
      actions.push(Action::Delete {
        uid: uid.clone(),
        href: i.href.clone(),
        etag: i.etag.clone(),
      });
    }
  }
  Ok(actions)
}

/// Returns the number of cards that could not be pushed.
pub fn push(dav: &Dav, dir: &Path, status: &mut Status) -> anyhow::Result<usize> {
  let mut failed = 0;
  let actions = plan_push(dir, status, &dav.path)?;
  for (n, action) in actions.into_iter().enumerate() {
    match action {
      Action::Put {
        uid,
        file,
        href,
        etag,
        new,
      } => {
        let content = std::fs::read_to_string(dir.join(&file))?;
        let mut headers = vec![("Content-Type", "text/vcard; charset=utf-8")];
        match &etag {
          _ if new => headers.push(("If-None-Match", "*")),
          Some(e) => headers.push(("If-Match", e.as_str())),
          None => {} // server gave no etag after our last upload
        }
        // Files use LF; RFC 6350 requires CRLF on the wire.
        let wire = content.replace("\r\n", "\n").replace('\n', "\r\n");
        let (code, new_etag, body) = dav.request("PUT", &href, &headers, wire)?;
        match code {
          200..=299 => {
            log::info!("uploaded {file}{}", if new { " (new)" } else { "" });
            status.items.insert(
              uid,
              Item {
                href,
                etag: new_etag,
                hash: sha(&content),
                dirty: false,
              },
            );
          }
          412 => {
            log::warn!("conflict: {file} changed on the server since the last pull, skipped (run pull first)");
            failed += 1;
          }
          _ => {
            log::error!("{file}: upload failed with {code}: {body}");
            failed += 1;
          }
        }
      }
      Action::Delete { uid, href, etag } => {
        let headers: Vec<(&str, &str)> = etag.iter().map(|e| ("If-Match", e.as_str())).collect();
        let (code, _, body) = dav.request("DELETE", &href, &headers, String::new())?;
        match code {
          200..=299 | 404 => {
            log::info!("deleted on server: {href}");
            status.items.remove(&uid);
          }
          412 => {
            log::warn!("conflict: {href} was deleted locally but changed on the server, skipped (run pull first)");
            failed += 1;
          }
          _ => {
            log::error!("{href}: delete failed with {code}: {body}");
            failed += 1;
          }
        }
      }
    }
    if n % 100 == 99 {
      status.save(dir)?;
    }
  }
  status.save(dir)?;
  Ok(failed)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::check::tests::temp_dir;

  const AT: country::Id = country::Id::AT;

  fn remote(href: &str, etag: &str, body: &str) -> DavItem {
    let data = format!("BEGIN:VCARD\r\nVERSION:3.0\r\n{body}\r\nEND:VCARD\r\n");
    DavItem {
      href: href.into(),
      etag: Some(etag.into()),
      data: Some(data),
      ..Default::default()
    }
  }

  fn files(dir: &Path) -> Vec<String> {
    let mut v: Vec<_> = check::load(dir).unwrap().0.into_iter().map(|e| e.filename).collect();
    v.sort();
    v
  }

  #[test]
  fn multistatus() {
    let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav">
 <d:response><d:href>/ab/</d:href><d:propstat><d:prop><d:getetag/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response>
 <d:response><d:href>/ab/a.vcf</d:href><d:propstat><d:prop><d:getetag>&quot;e1&quot;</d:getetag>
   <card:address-data>BEGIN:VCARD&#13;
FN:Tom &amp; Jerry&#13;
END:VCARD</card:address-data></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
 <d:response><d:href>/ab/b.vcf</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>
 <d:sync-token>http://sabre.io/ns/sync/42</d:sync-token>
</d:multistatus>"#;
    let (items, token) = parse_multistatus(xml).unwrap();
    assert_eq!(token.as_deref(), Some("http://sabre.io/ns/sync/42"));
    assert_eq!(items.len(), 3);
    assert_eq!(items[1].etag.as_deref(), Some("\"e1\""));
    assert_eq!(items[1].data.as_deref(), Some("BEGIN:VCARD\r\nFN:Tom & Jerry\r\nEND:VCARD"));
    assert!(items[2].gone && !items[1].gone);
  }

  #[test]
  fn pull_writes_formatted_named_files_and_reports_conflicts() {
    let dir = temp_dir("pull");
    let mut st = Status::default();
    let a = remote("/ab/1.vcf", "e1", "UID:1\nFN:Jane Doe\nTEL:+436641234567");
    assert_eq!(apply_pull(&dir, &mut st, vec![a], vec![], None, AT).unwrap(), 0);
    assert_eq!(files(&dir), ["Jane-Doe.vcf"]);
    let content = std::fs::read_to_string(dir.join("Jane-Doe.vcf")).unwrap();
    assert!(content.contains("TEL:+43 664 1234567\n") && !content.contains('\r'));
    assert!(st.items["1"].dirty, "formatting must be pushed back");

    // a server-side rename moves the file
    let b = remote("/ab/1.vcf", "e2", "UID:1\nFN:Jane Smith\nTEL:+436641234567");
    apply_pull(&dir, &mut st, vec![b], vec![], None, AT).unwrap();
    assert_eq!(files(&dir), ["Jane-Smith.vcf"]);

    // local edit + server edit = conflict, left alone
    std::fs::write(dir.join("Jane-Smith.vcf"), content.replace("Jane Doe", "Jane Smith").replace("1234567", "7654321"))
      .unwrap();
    let c = remote("/ab/1.vcf", "e3", "UID:1\nFN:Jane Smith\nEMAIL:j@x.org");
    assert_eq!(apply_pull(&dir, &mut st, vec![c], vec![], None, AT).unwrap(), 1);
    assert!(
      std::fs::read_to_string(dir.join("Jane-Smith.vcf"))
        .unwrap()
        .contains("7654321")
    );
    let c = remote("/ab/1.vcf", "e3", "UID:1\nFN:Jane Smith\nEMAIL:j@x.org");
    assert_eq!(apply_pull(&dir, &mut st, vec![c], vec![], Some(Prefer::Server), AT).unwrap(), 0);
    assert!(
      std::fs::read_to_string(dir.join("Jane-Smith.vcf"))
        .unwrap()
        .contains("j@x.org")
    );

    // server deletion removes an unedited file
    apply_pull(&dir, &mut st, vec![], vec!["/ab/1.vcf".into()], None, AT).unwrap();
    assert!(files(&dir).is_empty() && st.items.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
  }

  #[test]
  fn namesakes_get_uid_suffix() {
    let dir = temp_dir("namesakes");
    let mut st = Status::default();
    let a = remote("/ab/1.vcf", "e", "UID:11111111aaaa\nFN:Anna Huber");
    let b = remote("/ab/2.vcf", "e", "UID:22222222bbbb\nFN:Anna Huber");
    apply_pull(&dir, &mut st, vec![a, b], vec![], None, AT).unwrap();
    assert_eq!(files(&dir), ["Anna-Huber-22222222.vcf", "Anna-Huber.vcf"]);
    std::fs::remove_dir_all(dir).unwrap();
  }

  #[test]
  fn push_plan() {
    let dir = temp_dir("push");
    let mut st = Status::default();
    let a = remote("/ab/1.vcf", "e1", "UID:1\nFN:A");
    let b = remote("/ab/2.vcf", "e2", "UID:2\nFN:B");
    apply_pull(&dir, &mut st, vec![a, b], vec![], None, AT).unwrap();
    for i in st.items.values_mut() {
      i.dirty = false; // pretend formatting was already pushed
    }
    assert!(plan_push(&dir, &st, "/ab/").unwrap().is_empty());

    std::fs::remove_file(dir.join("A.vcf")).unwrap();
    std::fs::write(dir.join("B.vcf"), "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:2\r\nFN:B\r\nNOTE:x\r\nEND:VCARD\r\n")
      .unwrap();
    std::fs::write(dir.join("C.vcf"), "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:3\r\nFN:C\r\nEND:VCARD\r\n").unwrap();
    let plan = plan_push(&dir, &st, "/ab/").unwrap();
    assert_eq!(
      plan,
      vec![
        Action::Put {
          uid: "2".into(),
          file: "B.vcf".into(),
          href: "/ab/2.vcf".into(),
          etag: Some("e2".into()),
          new: false
        },
        Action::Put {
          uid: "3".into(),
          file: "C.vcf".into(),
          href: "/ab/3.vcf".into(),
          etag: None,
          new: true
        },
        Action::Delete {
          uid: "1".into(),
          href: "/ab/1.vcf".into(),
          etag: Some("e1".into())
        },
      ]
    );
    std::fs::remove_dir_all(dir).unwrap();
  }
}
