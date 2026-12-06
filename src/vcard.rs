//! Minimal lossless vCard parser and canonical writer.
//! (vobject drops repeated parameters like `TYPE=CELL;TYPE=VOICE`, so we roll our own.)
use anyhow::{anyhow, bail};

#[derive(Clone, Debug, PartialEq)]
pub struct Prop {
  pub group: Option<String>,
  pub name: String,
  /// (KEY, raw value incl. quotes). KEY is empty for vCard 2.1 bare params like `TEL;CELL:`.
  pub params: Vec<(String, String)>,
  pub value: String,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Card {
  pub props: Vec<Prop>,
}

impl Prop {
  pub fn new(name: &str, value: &str) -> Self {
    Prop { group: None, name: name.into(), params: vec![], value: value.into() }
  }
}

impl Card {
  pub fn get(&self, name: &str) -> Option<&str> {
    self.props.iter().find(|p| p.name == name).map(|p| p.value.as_str())
  }

  pub fn uid(&self) -> Option<&str> {
    self.get("UID").map(str::trim).filter(|s| !s.is_empty())
  }

  /// FN with vCard escapes resolved.
  pub fn full_name(&self) -> Option<String> {
    let v = self.get("FN")?.trim();
    (!v.is_empty()).then(|| unescape(v))
  }
}

pub fn unescape(s: &str) -> String {
  let mut out = String::with_capacity(s.len());
  let mut chars = s.chars();
  while let Some(c) = chars.next() {
    if c == '\\' {
      match chars.next() {
        Some('n') | Some('N') => out.push(' '),
        Some(other) => out.push(other),
        None => {}
      }
    } else {
      out.push(c);
    }
  }
  out
}

/// Split `s` on `sep`, ignoring separators inside double quotes.
fn split_unquoted(s: &str, sep: char) -> Vec<&str> {
  let (mut parts, mut start, mut quoted) = (vec![], 0, false);
  for (i, c) in s.char_indices() {
    if c == '"' {
      quoted = !quoted;
    } else if c == sep && !quoted {
      parts.push(&s[start..i]);
      start = i + 1;
    }
  }
  parts.push(&s[start..]);
  parts
}

fn parse_line(line: &str) -> anyhow::Result<Prop> {
  // The first unquoted ':' ends the name/params part.
  let mut quoted = false;
  let colon = line
    .char_indices()
    .find(|&(_, c)| {
      if c == '"' {
        quoted = !quoted;
      }
      c == ':' && !quoted
    })
    .map(|(i, _)| i)
    .ok_or_else(|| anyhow!("missing ':' in line {line:?}"))?;
  let (head, value) = (&line[..colon], &line[colon + 1..]);
  let mut parts = split_unquoted(head, ';').into_iter();
  let full_name = parts.next().unwrap_or_default();
  let (group, name) = match full_name.split_once('.') {
    Some((g, n)) => (Some(g.to_string()), n),
    None => (None, full_name),
  };
  if name.is_empty() {
    bail!("missing property name in line {line:?}");
  }
  let params = parts
    .filter(|p| !p.is_empty())
    .map(|p| match p.split_once('=') {
      Some((k, v)) => (k.to_uppercase(), v.to_string()),
      None => (String::new(), p.to_string()),
    })
    .collect();
  Ok(Prop { group, name: name.to_uppercase(), params, value: value.to_string() })
}

/// Unfold and parse every content line (shared with the iCalendar parser).
pub(crate) fn content_lines(input: &str) -> anyhow::Result<Vec<Prop>> {
  // Unfold: continuation lines start with space/tab; vCard 2.1 quoted-printable uses a trailing '='.
  let mut lines: Vec<String> = vec![];
  for raw in input.split('\n') {
    let raw = raw.strip_suffix('\r').unwrap_or(raw);
    match lines.last_mut() {
      Some(last) if raw.starts_with([' ', '\t']) => last.push_str(&raw[1..]),
      Some(last) if last.ends_with('=') && last.to_uppercase().contains("QUOTED-PRINTABLE") => {
        last.pop();
        last.push_str(raw)
      }
      _ if raw.is_empty() => {}
      _ => lines.push(raw.to_string()),
    }
  }
  lines.iter().map(|l| parse_line(l)).collect()
}

pub fn parse(input: &str) -> anyhow::Result<Card> {
  let mut props = content_lines(input)?;
  let is = |p: Option<&Prop>, name: &str| p.is_some_and(|p| p.name == name && p.value.eq_ignore_ascii_case("VCARD"));
  if !is(props.first(), "BEGIN") || !is(props.last(), "END") {
    bail!("not a single BEGIN:VCARD ... END:VCARD block");
  }
  props.pop();
  props.remove(0);
  if props.iter().any(|p| p.name == "BEGIN" || p.name == "END") {
    bail!("nested components or multiple cards per file are not supported");
  }
  Ok(Card { props })
}

fn order(name: &str) -> (u8, &str) {
  match name {
    "VERSION" => (0, ""),
    "UID" => (1, ""),
    "FN" => (2, ""),
    "N" => (3, ""),
    _ => (4, name),
  }
}

/// Fold to lines of at most 75 octets (RFC 6350 §3.2), never splitting a UTF-8 char.
fn fold(line: &str, out: &mut String) {
  let mut rest = line;
  let mut limit = 75;
  loop {
    if rest.len() <= limit {
      out.push_str(rest);
      out.push('\n');
      return;
    }
    let mut cut = limit;
    while !rest.is_char_boundary(cut) {
      cut -= 1;
    }
    out.push_str(&rest[..cut]);
    out.push_str("\n ");
    rest = &rest[cut..];
    limit = 74; // continuation lines start with a space
  }
}

/// Canonical serialization: VERSION, UID, FN, N, then the rest by name; same-name properties keep their order.
pub fn format(card: &Card) -> String {
  let mut props: Vec<&Prop> = card.props.iter().collect();
  props.sort_by(|a, b| order(&a.name).cmp(&order(&b.name)));
  let mut out = String::from("BEGIN:VCARD\n");
  for p in props {
    write_prop(p, &mut out);
  }
  out.push_str("END:VCARD\n");
  out
}

/// One property as folded content line(s), parameters sorted by key.
pub(crate) fn write_prop(p: &Prop, out: &mut String) {
  let mut line = String::new();
  if let Some(g) = &p.group {
    line.push_str(g);
    line.push('.');
  }
  line.push_str(&p.name);
  let mut params: Vec<_> = p.params.iter().collect();
  params.sort_by(|a, b| a.0.cmp(&b.0));
  for (k, v) in params {
    line.push(';');
    if !k.is_empty() {
      line.push_str(k);
      line.push('=');
    }
    line.push_str(v);
  }
  line.push(':');
  line.push_str(&p.value);
  fold(&line, out);
}

/// Property names whose set of values differs between two cards (for change reports).
pub fn changed_fields(old: &Card, new: &Card) -> Vec<String> {
  fn collect<'a>(c: &'a Card, name: &str) -> Vec<(&'a Vec<(String, String)>, &'a String)> {
    let mut v: Vec<_> = c.props.iter().filter(|p| p.name == name).map(|p| (&p.params, &p.value)).collect();
    v.sort();
    v
  }
  let mut names: Vec<&str> = old.props.iter().chain(&new.props).map(|p| p.name.as_str()).collect();
  names.sort();
  names.dedup();
  names.into_iter().filter(|n| collect(old, n) != collect(new, n)).map(String::from).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  const MESSY: &str = "BEGIN:VCARD\nTEL;TYPE=CELL;TYPE=VOICE:+43 664 1234567\nfn:Jane Doe\nitem1.EMAIL;type=INTERNET:jane@example.com\nVERSION:3.0\nNOTE:a very long note that definitely needs folding because it is longer than seventy-five octets ü\nN:Doe;Jane;;;\nUID:abc\nEND:VCARD\n";

  pub fn fixtures() -> Vec<(String, String)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut v: Vec<_> = std::fs::read_dir(dir)
      .unwrap()
      .map(|e| e.unwrap().path())
      .map(|p| (p.display().to_string(), std::fs::read_to_string(p).unwrap()))
      .collect();
    v.push(("MESSY".into(), MESSY.into()));
    v
  }

  #[test]
  fn format_is_idempotent() {
    for (name, src) in fixtures() {
      let once = format(&parse(&src).unwrap());
      assert_eq!(once, format(&parse(&once).unwrap()), "{name}");
      assert!(once.lines().all(|l| l.len() <= 75), "{name}: line too long");
    }
  }

  #[test]
  fn format_ignores_input_order() {
    for (name, src) in fixtures() {
      let card = parse(&src).unwrap();
      // reverse the order of property names; same-name properties keep their relative order
      let mut names: Vec<&str> = card.props.iter().map(|p| p.name.as_str()).collect();
      names.dedup();
      names.reverse();
      let mut shuffled = Card::default();
      for n in names {
        if !shuffled.props.iter().any(|p| p.name == n) {
          shuffled.props.extend(card.props.iter().filter(|p| p.name == n).cloned());
        }
      }
      assert_eq!(format(&card), format(&shuffled), "{name}");
    }
  }

  #[test]
  fn lossless_round_trip() {
    let card = parse(MESSY).unwrap();
    let out = format(&card);
    assert!(out.starts_with("BEGIN:VCARD\nVERSION:3.0\nUID:abc\nFN:Jane Doe\nN:Doe;Jane;;;\n"));
    assert!(out.contains("TEL;TYPE=CELL;TYPE=VOICE:+43 664 1234567\n"));
    assert!(out.contains("item1.EMAIL;TYPE=INTERNET:"));
    assert_eq!(parse(&out).unwrap().get("NOTE"), card.get("NOTE"));
  }

  #[test]
  fn changed_fields_lists_differences() {
    let a = parse(MESSY).unwrap();
    let mut b = a.clone();
    b.props.iter_mut().find(|p| p.name == "TEL").unwrap().value = "+1".into();
    b.props.push(Prop::new("NICKNAME", "J"));
    assert_eq!(changed_fields(&a, &b), vec!["NICKNAME", "TEL"]);
  }
}
