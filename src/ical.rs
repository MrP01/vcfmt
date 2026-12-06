//! Lossless iCalendar (RFC 5545) parser and canonical writer, one VCALENDAR per file,
//! as CalDAV stores it: one event (master plus its RECURRENCE-ID overrides) and its VTIMEZONEs.
use crate::check::Entry;
use crate::rules::sanitize_filename;
use crate::vcard::{self, Prop};
use anyhow::{anyhow, bail};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Component {
  pub name: String,
  pub props: Vec<Prop>,
  pub children: Vec<Component>,
}

impl Component {
  pub fn get(&self, name: &str) -> Option<&str> {
    self.props.iter().find(|p| p.name == name).map(|p| p.value.as_str())
  }

  /// The event/task/journal the file is about: the one without RECURRENCE-ID, else the first override.
  pub fn master(&self) -> Option<&Component> {
    let items = || self.children.iter().filter(|c| c.name != "VTIMEZONE");
    items().find(|c| c.get("RECURRENCE-ID").is_none()).or_else(|| items().next())
  }

  pub fn uid(&self) -> Option<&str> {
    self.master()?.get("UID").map(str::trim).filter(|s| !s.is_empty())
  }
}

pub fn parse(input: &str) -> anyhow::Result<Component> {
  let mut stack: Vec<Component> = vec![];
  let mut done = None;
  for p in vcard::content_lines(input)? {
    if done.is_some() {
      bail!("content after END:VCALENDAR");
    }
    match p.name.as_str() {
      "BEGIN" => stack.push(Component { name: p.value.trim().to_uppercase(), ..Default::default() }),
      "END" => {
        let c = stack.pop().ok_or_else(|| anyhow!("END:{} without BEGIN", p.value))?;
        if !c.name.eq_ignore_ascii_case(p.value.trim()) {
          bail!("BEGIN:{} closed by END:{}", c.name, p.value);
        }
        match stack.last_mut() {
          Some(parent) => parent.children.push(c),
          None => done = Some(c),
        }
      }
      _ => stack.last_mut().ok_or_else(|| anyhow!("property {} outside BEGIN:VCALENDAR", p.name))?.props.push(p),
    }
  }
  if let Some(c) = stack.last() {
    bail!("BEGIN:{} is never closed", c.name);
  }
  match done {
    Some(c) if c.name == "VCALENDAR" => Ok(c),
    _ => bail!("not a single BEGIN:VCALENDAR ... END:VCALENDAR block"),
  }
}

fn order(name: &str) -> (u8, &str) {
  let first = ["VERSION", "PRODID", "UID", "RECURRENCE-ID", "SUMMARY", "DTSTART", "DTEND", "DUE", "DURATION", "RRULE"];
  match first.iter().position(|n| *n == name) {
    Some(i) => (i as u8, ""),
    None => (u8::MAX, name),
  }
}

fn write(c: &Component, out: &mut String) {
  out.push_str(&format!("BEGIN:{}\n", c.name));
  let mut props: Vec<&Prop> = c.props.iter().collect();
  props.sort_by(|a, b| order(&a.name).cmp(&order(&b.name)));
  for p in props {
    vcard::write_prop(p, out);
  }
  let mut children: Vec<&Component> = c.children.iter().collect();
  if c.name == "VCALENDAR" {
    // Timezones first, then the master, then overrides by RECURRENCE-ID. Nested components keep their order.
    children.sort_by_key(|k| (k.name != "VTIMEZONE", k.get("TZID"), k.get("RECURRENCE-ID")));
  }
  for k in children {
    write(k, out);
  }
  out.push_str(&format!("END:{}\n", c.name));
}

/// Canonical serialization: VERSION, PRODID, UID, RECURRENCE-ID, SUMMARY, dates, RRULE, then the rest by name.
pub fn format(cal: &Component) -> String {
  let mut out = String::new();
  write(cal, &mut out);
  out
}

/// At most `max` chars, cut at a `-` word boundary when there is one.
fn shorten(slug: &str, max: usize) -> String {
  if slug.chars().count() <= max {
    return slug.into();
  }
  let cut: String = slug.chars().take(max + 1).collect();
  match cut.rfind('-') {
    Some(i) if i > 0 => cut[..i].into(),
    _ => cut.chars().take(max).collect(),
  }
}

/// `2026/2026-12-24-Christmas-dinner` (add `.ics`), from the master's DTSTART (tasks: DUE, then DTSTART);
/// `undated/<summary>` without one.
// ponytail: UTC times (`...T230000Z`) use the UTC date, which can be a day off from the local one; convert with
// the local zone if that bites.
pub fn base_name(cal: &Component) -> String {
  let master = cal.master();
  let summary = master.and_then(|m| m.get("SUMMARY")).map(vcard::unescape).unwrap_or_default();
  let slug = shorten(&sanitize_filename(&summary), 40);
  let slug = if slug.is_empty() { "untitled".into() } else { slug };
  let date = master.and_then(|m| match m.name.as_str() {
    "VTODO" => m.get("DUE").or(m.get("DTSTART")),
    _ => m.get("DTSTART"),
  });
  match date.map(str::trim).filter(|d| d.len() >= 8 && d[..8].bytes().all(|b| b.is_ascii_digit())) {
    Some(d) => format!("{}/{}-{}-{}-{slug}", &d[..4], &d[..4], &d[4..6], &d[6..8]),
    None => format!("undated/{slug}"),
  }
}

/// Properties of all events/tasks in the file as one flat list, for UID lookup and change reports.
pub fn fields(cal: &Component) -> vcard::Card {
  let items = cal.children.iter().filter(|c| c.name != "VTIMEZONE");
  vcard::Card { props: items.flat_map(|c| c.props.iter().cloned()).collect() }
}

/// Load all `*.ics` files below `dir`, skipping dot-directories (`.git`, `.vcfmt`). Filenames are relative paths.
/// Unparseable files are returned as (filename, error).
pub fn load(dir: &Path) -> anyhow::Result<(Vec<Entry>, Vec<(String, String)>)> {
  fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for e in dir.read_dir()? {
      let e = e?;
      let ty = e.file_type()?;
      let name = e.file_name().to_string_lossy().into_owned();
      if ty.is_dir() && !name.starts_with('.') {
        walk(root, &e.path(), out)?;
      } else if ty.is_file() && name.ends_with(".ics") {
        out.push(e.path().strip_prefix(root).unwrap().to_path_buf());
      }
    }
    Ok(())
  }
  let mut paths = vec![];
  walk(dir, dir, &mut paths)?;
  let (mut entries, mut errors) = (vec![], vec![]);
  for path in paths {
    let filename = path.to_string_lossy().into_owned();
    let original = std::fs::read_to_string(dir.join(&path))?;
    match parse(&original) {
      Ok(cal) => entries.push(Entry { filename, original, card: fields(&cal) }),
      Err(err) => errors.push((filename, err.to_string())),
    }
  }
  entries.sort_by(|a, b| a.filename.cmp(&b.filename));
  Ok((entries, errors))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn fixtures() -> Vec<(String, String)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ics");
    let mut v: Vec<_> = std::fs::read_dir(dir)
      .unwrap()
      .map(|e| e.unwrap().path())
      .map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), std::fs::read_to_string(p).unwrap()))
      .collect();
    v.sort();
    v
  }

  #[test]
  fn format_is_idempotent_and_lossless() {
    for (name, src) in fixtures() {
      let cal = parse(&src).unwrap();
      let once = format(&cal);
      assert_eq!(once, format(&parse(&once).unwrap()), "{name}");
      assert!(once.lines().all(|l| l.len() <= 75), "{name}: line too long");
      // same components and properties, only reordered
      let count = |s: &str| s.lines().filter(|l| !l.starts_with(' ')).count();
      assert_eq!(count(&once), count(&src.replace("\r\n", "\n")), "{name}");
    }
  }

  #[test]
  fn filenames() {
    let names: Vec<_> =
      fixtures().iter().map(|(f, src)| (f.clone(), format!("{}.ics", base_name(&parse(src).unwrap())))).collect();
    assert_eq!(
      names,
      [
        ("allday.ics".into(), "2026/2026-12-24-Christmas-Eve-at-Grandma's.ics".into()),
        ("google-recurring.ics".into(), "2026/2026-01-12-Weekly-sync.ics".into()),
        ("long-summary.ics".into(), "2027/2027-03-01-Quarterly-planning-meeting-with-the.ics".into()),
        ("todo-undated.ics".into(), "undated/Renew-passport.ics".into()),
      ]
    );
  }

  #[test]
  fn master_comes_before_overrides() {
    let src = fixtures().into_iter().find(|(f, _)| f == "google-recurring.ics").unwrap().1;
    let out = format(&parse(&src).unwrap());
    let pos = |s: &str| out.find(s).unwrap();
    assert!(pos("BEGIN:VTIMEZONE") < pos("RRULE:") && pos("RRULE:") < pos("RECURRENCE-ID"));
    assert_eq!(parse(&src).unwrap().uid(), Some("weekly-sync@example.com"));
  }

  #[test]
  fn rejects_broken_nesting() {
    assert!(parse("BEGIN:VCALENDAR\nBEGIN:VEVENT\nEND:VCALENDAR\n").is_err());
    assert!(parse("BEGIN:VCALENDAR\nBEGIN:VEVENT\nEND:VEVENT\n").is_err());
    assert!(parse("BEGIN:VCARD\nEND:VCARD\n").is_err());
  }
}
