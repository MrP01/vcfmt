//! Lint rules. Per-card rules mutate the card when `fix` is set; directory rules only report.
use crate::vcard::{Card, Prop};
use phonenumber::{Mode, country};
use std::collections::BTreeMap;

pub struct Finding {
  pub message: String,
  pub fixed: bool,
}

fn found(out: &mut Vec<Finding>, message: String, fixed: bool) {
  out.push(Finding { message, fixed });
}

#[derive(Clone, Copy, PartialEq, Debug, clap::ValueEnum)]
pub enum Rule {
  /// Phone numbers in international format (asks before guessing a country code)
  Phone,
  /// The same phone number twice in one contact
  DuplicateTel,
  /// The same email address twice in one contact
  DuplicateEmail,
  /// Email addresses trimmed and lowercase
  Email,
  /// Every contact has a UID (fix generates one)
  Uid,
  /// Every contact has a full name (FN)
  Fn,
  /// Files named after the contact, e.g. Jane-Doe.vcf
  Filename,
  /// Same UID (error) or name, phone, email (note) in several contacts; fix merges same-name/UID contacts (asks)
  Duplicates,
  /// Canonical property order, LF line endings, 75-octet folding
  Format,
}

impl Rule {
  pub fn all() -> &'static [Rule] {
    <Rule as clap::ValueEnum>::value_variants()
  }
}

/// Asked before guessing a country code. Receives the question, returns whether to apply.
pub type Confirm<'a> = dyn FnMut(&str) -> bool + 'a;

pub fn check_card(
  card: &mut Card,
  rules: &[Rule],
  fix: bool,
  region: country::Id,
  confirm: &mut Confirm,
) -> Vec<Finding> {
  let mut out = vec![];
  let name = card.full_name().unwrap_or_else(|| "(no name)".into());

  if rules.contains(&Rule::Fn) && card.full_name().is_none() {
    found(&mut out, "missing FN (full name)".into(), false);
  }
  if rules.contains(&Rule::Uid) && card.uid().is_none() {
    if fix {
      card.props.retain(|p| p.name != "UID");
      card.props.push(Prop::new("UID", &uuid::Uuid::new_v4().to_string()));
    }
    found(&mut out, "missing UID".into(), fix);
  }

  for p in card
    .props
    .iter_mut()
    .filter(|p| p.name == "TEL" && rules.contains(&Rule::Phone))
  {
    let (scheme, number) = match p.value.strip_prefix("tel:") {
      Some(n) => ("tel:", n.to_string()),
      None => ("", p.value.clone()),
    };
    let label = p.params.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>().join(",");
    match phonenumber::parse(None, &number) {
      Ok(n) if n.is_valid() => {
        let ideal = n.format().mode(Mode::International).to_string();
        if ideal != number {
          found(&mut out, format!("TEL {label} {number:?} should be {ideal:?}"), fix);
          if fix {
            p.value = format!("{scheme}{ideal}");
          }
        }
      }
      _ => match phonenumber::parse(Some(region), &number) {
        Ok(n) if n.is_valid() => {
          let ideal = n.format().mode(Mode::International).to_string();
          let apply = fix && confirm(&format!("{name}: TEL {number:?} has no country code. Use {ideal:?}?"));
          if apply {
            p.value = format!("{scheme}{ideal}");
          }
          found(&mut out, format!("TEL {label} {number:?} has no country code (maybe {ideal:?})"), apply);
        }
        _ => found(&mut out, format!("TEL {label} {number:?} is not a valid phone number"), false),
      },
    }
  }

  // Duplicate numbers/addresses within the card: keep the first occurrence.
  let mut seen = vec![];
  let mut dupes = vec![];
  for (i, p) in card.props.iter().enumerate() {
    let key = match p.name.as_str() {
      "TEL" if rules.contains(&Rule::DuplicateTel) => normalize_tel(&p.value),
      "EMAIL" if rules.contains(&Rule::DuplicateEmail) => normalize_email(&p.value),
      _ => continue,
    };
    if seen.contains(&(&p.name, key.clone())) {
      dupes.push(i);
      found(&mut out, format!("{} {:?} appears twice", p.name, p.value), fix);
    } else {
      seen.push((&p.name, key));
    }
  }
  if fix {
    for i in dupes.into_iter().rev() {
      card.props.remove(i);
    }
  }

  for p in card
    .props
    .iter_mut()
    .filter(|p| p.name == "EMAIL" && rules.contains(&Rule::Email))
  {
    let ideal = normalize_email(&p.value);
    if ideal != p.value {
      found(&mut out, format!("EMAIL {:?} should be {ideal:?}", p.value), fix);
      if fix {
        p.value = ideal;
      }
    }
  }
  out
}

/// Comparison key for phone numbers: digits and leading '+' only.
fn normalize_tel(v: &str) -> String {
  let v = v.strip_prefix("tel:").unwrap_or(v);
  v.chars().filter(|c| c.is_ascii_digit() || *c == '+').collect()
}

fn normalize_email(v: &str) -> String {
  v.trim().to_lowercase()
}

/// `Jürgen Müller` -> `Jürgen-Müller.vcf`; keeps Unicode, drops characters unsafe in filenames.
pub fn sanitize_filename(full_name: &str) -> String {
  let cleaned: String = full_name
    .chars()
    .filter(|c| *c != '.' && !c.is_control())
    .map(|c| {
      if "/\\:*?\"<>|".contains(c) || c.is_whitespace() {
        ' '
      } else {
        c
      }
    })
    .collect();
  cleaned.split_whitespace().collect::<Vec<_>>().join("-")
}

/// Ideal filename per card, deterministic and collision-free.
/// Colliding names get `-<first 8 UID chars>`, except the card that already owns the plain name
/// (or, if none does, the one with the smallest UID) - so adding a namesake never renames an existing file.
pub fn ideal_filenames(cards: &[(&str, &Card)]) -> Vec<String> {
  let base: Vec<String> = cards
    .iter()
    .map(|(_, c)| sanitize_filename(&c.full_name().unwrap_or_default()))
    .map(|b| if b.is_empty() { "unnamed".into() } else { b })
    .collect();
  let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
  for (i, b) in base.iter().enumerate() {
    groups.entry(b.as_str()).or_default().push(i);
  }
  let mut out: Vec<String> = base.iter().map(|b| format!("{b}.vcf")).collect();
  for (b, idx) in groups.into_iter().filter(|(_, idx)| idx.len() > 1) {
    let plain = format!("{b}.vcf");
    let uid = |i: usize| cards[i].1.uid().unwrap_or(cards[i].0).to_string();
    let keeper = idx
      .iter()
      .copied()
      .find(|&i| cards[i].0 == plain)
      .unwrap_or_else(|| *idx.iter().min_by_key(|&&i| uid(i)).unwrap());
    for i in idx.into_iter().filter(|&i| i != keeper) {
      let short: String = uid(i)
        .trim_start_matches("urn:uuid:")
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(8)
        .collect();
      out[i] = format!("{b}-{short}.vcf");
    }
  }
  out
}

/// Cross-card duplicates. Returns (filename, message, is_error): duplicate UIDs are errors, the rest notes.
pub fn duplicates(cards: &[(&str, &Card)]) -> Vec<(String, String, bool)> {
  let mut index: BTreeMap<(&str, String), Vec<&str>> = BTreeMap::new();
  for (file, card) in cards {
    let mut keys = vec![];
    keys.extend(card.uid().map(|u| ("UID", u.to_string())));
    keys.extend(card.full_name().map(|n| ("FN", n)));
    keys.extend(
      card
        .props
        .iter()
        .filter(|p| p.name == "TEL")
        .map(|p| ("TEL", normalize_tel(&p.value))),
    );
    keys.extend(
      card
        .props
        .iter()
        .filter(|p| p.name == "EMAIL")
        .map(|p| ("EMAIL", normalize_email(&p.value))),
    );
    keys.sort();
    keys.dedup();
    for k in keys {
      index.entry(k).or_default().push(file);
    }
  }
  let mut out = vec![];
  for ((kind, value), files) in index.into_iter().filter(|(_, f)| f.len() > 1) {
    for f in &files {
      let others: Vec<_> = files.iter().filter(|o| *o != f).copied().collect();
      out.push((f.to_string(), format!("{kind} {value:?} also in {}", others.join(", ")), kind == "UID"));
    }
  }
  out
}

/// Pairs (keeper, other, reason) of cards with the same UID or FN, likely one contact twice.
/// Shared TEL/EMAIL alone is no reason: families and offices share those.
/// The keeper is the card already named after the contact, else the smallest UID, so all pairs of a group agree.
pub fn merge_candidates(cards: &[(&str, &Card)]) -> Vec<(usize, usize, &'static str)> {
  let mut groups: BTreeMap<(&str, String), Vec<usize>> = BTreeMap::new();
  for (i, (_, card)) in cards.iter().enumerate() {
    if let Some(uid) = card.uid() {
      groups.entry(("same UID", uid.to_string())).or_default().push(i);
    }
    if let Some(name) = card.full_name() {
      groups.entry(("same name", name)).or_default().push(i);
    }
  }
  let rank = |i: usize| {
    let (file, card) = cards[i];
    let plain = format!("{}.vcf", sanitize_filename(&card.full_name().unwrap_or_default()));
    (file != plain, card.uid().unwrap_or(file).to_string())
  };
  let mut out: Vec<(usize, usize, &'static str)> = vec![];
  for ((why, _), idx) in groups {
    for (n, &a) in idx.iter().enumerate() {
      for &b in &idx[n + 1..] {
        let (k, o) = if rank(a) <= rank(b) { (a, b) } else { (b, a) };
        if !out.iter().any(|&(k2, o2, _)| (k2, o2) == (k, o)) {
          out.push((k, o, why));
        }
      }
    }
  }
  out
}

/// One value per contact: on merge the keeper's wins and the other's is reported as dropped.
const SINGLE: &[&str] = &[
  "FN",
  "N",
  "BDAY",
  "ANNIVERSARY",
  "GENDER",
  "KIND",
  "ORG",
  "TITLE",
  "ROLE",
  "PHOTO",
  "LOGO",
  "SOUND",
];
/// Bookkeeping, the keeper's is kept silently.
const META: &[&str] = &["VERSION", "UID", "REV", "PRODID"];

/// Merge `other` into `keeper`: repeatable properties are added, single ones fill gaps, NOTEs are joined.
/// Returns the values of `other` that were dropped because the keeper has a different one.
/// Run the duplicate-tel/email fixes afterwards to drop numbers and addresses both cards had.
pub fn merge(keeper: &mut Card, other: Card) -> Vec<String> {
  let mut dropped = vec![];
  let mut groups: BTreeMap<String, String> = BTreeMap::new();
  let mut n = 1;
  for mut p in other.props {
    if p.group.is_none()
      && keeper
        .props
        .iter()
        .any(|k| k.group.is_none() && k.name == p.name && k.value == p.value)
    {
      continue;
    }
    // Groups (item1.EMAIL + item1.X-ABLabel) are per card: rename to one the keeper does not use.
    if let Some(g) = &mut p.group {
      *g = groups
        .entry(g.clone())
        .or_insert_with(|| {
          while keeper
            .props
            .iter()
            .any(|k| k.group.as_deref() == Some(&format!("item{n}")))
          {
            n += 1;
          }
          n += 1;
          format!("item{}", n - 1)
        })
        .clone();
    }
    match keeper.props.iter_mut().find(|k| k.name == p.name) {
      Some(_) if META.contains(&p.name.as_str()) => {}
      Some(k) if p.name == "NOTE" => k.value = format!("{}\\n\\n{}", k.value, p.value),
      Some(_) if SINGLE.contains(&p.name.as_str()) => dropped.push(format!("{} {:?}", p.name, p.value)),
      _ => keeper.props.push(p),
    }
  }
  dropped
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::vcard::parse;

  fn card(body: &str) -> Card {
    parse(&format!("BEGIN:VCARD\nVERSION:3.0\n{body}\nEND:VCARD\n")).unwrap()
  }

  fn fix(c: &mut Card, answer: bool) -> Vec<Finding> {
    check_card(c, Rule::all(), true, country::Id::AT, &mut |_| answer)
  }

  #[test]
  fn phone_numbers() {
    let mut c = card("UID:1\nFN:A\nTEL:+436641234567\nTEL:0664 7654321\nTEL:tel:+43-1-5874321\nTEL:nope");
    let f =
      check_card(&mut c.clone(), Rule::all(), false, country::Id::AT, &mut |_| panic!("must not ask without --fix"));
    assert!(check_card(&mut c.clone(), &[Rule::Email], true, country::Id::AT, &mut |_| panic!()).is_empty());
    assert_eq!(f.len(), 4);
    assert!(f.iter().all(|f| !f.fixed));

    let f = fix(&mut c.clone(), false);
    assert_eq!(f.iter().filter(|f| f.fixed).count(), 2, "no country-code guess without confirmation");

    let f = fix(&mut c, true);
    assert_eq!(f.iter().filter(|f| !f.fixed).count(), 1, "only the invalid number remains");
    let tels: Vec<_> = c
      .props
      .iter()
      .filter(|p| p.name == "TEL")
      .map(|p| p.value.as_str())
      .collect();
    assert_eq!(tels, ["+43 664 1234567", "+43 664 7654321", "tel:+43 1 5874321", "nope"]);
  }

  #[test]
  fn duplicate_tel_in_card_is_removed() {
    let mut c = card("UID:1\nFN:A\nTEL;TYPE=CELL:+43 664 1234567\nTEL;TYPE=HOME:+436641234567");
    fix(&mut c, false);
    assert_eq!(c.props.iter().filter(|p| p.name == "TEL").count(), 1);
    assert!(fix(&mut c, false).is_empty(), "fixing is idempotent");
  }

  #[test]
  fn duplicate_email_in_card_is_removed() {
    let mut c = card("UID:1\nFN:A\nEMAIL;TYPE=WORK:jane@x.org\nEMAIL;TYPE=HOME: Jane@X.org");
    let f = fix(&mut c, false);
    assert_eq!(f.len(), 1);
    assert_eq!(c.props.iter().filter(|p| p.name == "EMAIL").count(), 1);
    assert!(check_card(&mut c.clone(), &[Rule::DuplicateTel], true, country::Id::AT, &mut |_| false).is_empty());
  }

  #[test]
  fn uid_fn_email() {
    let mut c = card("EMAIL: Foo@Example.COM ");
    let f = fix(&mut c, false);
    assert_eq!(f.len(), 3);
    assert_eq!(f.iter().filter(|f| !f.fixed).count(), 1, "missing FN is not fixable");
    assert!(c.uid().is_some());
    assert_eq!(c.get("EMAIL"), Some("foo@example.com"));
  }

  #[test]
  fn filenames() {
    assert_eq!(sanitize_filename(" Dr. Jürgen  Müller/Huber "), "Dr-Jürgen-Müller-Huber");
    let a = card("UID:bbbbbbbb-1\nFN:Anna Huber");
    let b = card("UID:aaaaaaaa-2\nFN:Anna Huber");
    let c = card("UID:c\nFN:Other");
    // nobody owns the plain name: smallest UID gets it
    let names = ideal_filenames(&[("x.vcf", &a), ("y.vcf", &b), ("z.vcf", &c)]);
    assert_eq!(names, ["Anna-Huber-bbbbbbbb.vcf", "Anna-Huber.vcf", "Other.vcf"]);
    // existing owner keeps it, regardless of order
    let names = ideal_filenames(&[("y.vcf", &b), ("Anna-Huber.vcf", &a)]);
    assert_eq!(names, ["Anna-Huber-aaaaaaaa.vcf", "Anna-Huber.vcf"]);
  }

  #[test]
  fn merge_cards() {
    let mut keeper = card("UID:1\nFN:Jane Doe\nTEL:+43 664 1234567\nitem1.EMAIL:j@a.org\nitem1.X-ABLabel:Work\nNOTE:a");
    let other = card(
      "UID:2\nFN:Jane Doe\nBDAY:1990-01-02\nTEL:+436641234567\nitem1.EMAIL:j@b.org\nitem1.X-ABLabel:Home\nNOTE:b\nORG:X",
    );
    keeper.props.push(Prop::new("ORG", "Y"));
    assert_eq!(merge(&mut keeper, other), [r#"ORG "X""#]);
    check_card(&mut keeper, &[Rule::DuplicateTel], true, country::Id::AT, &mut |_| false);
    let got = |c: &Card| {
      c.props
        .iter()
        .map(|p| format!("{}.{}:{}", p.group.as_deref().unwrap_or(""), p.name, p.value))
        .collect::<Vec<_>>()
    };
    assert_eq!(
      got(&keeper),
      [
        ".VERSION:3.0",
        ".UID:1",
        ".FN:Jane Doe",
        ".TEL:+43 664 1234567",
        "item1.EMAIL:j@a.org",
        "item1.X-ABLABEL:Work",
        ".NOTE:a\\n\\nb",
        ".ORG:Y",
        ".BDAY:1990-01-02",
        "item2.EMAIL:j@b.org",
        "item2.X-ABLABEL:Home",
      ]
    );
  }

  #[test]
  fn merge_candidates_agree_on_keeper() {
    let a = card("UID:b\nFN:Jane Doe");
    let b = card("UID:a\nFN:Jane Doe");
    let c = card("UID:c\nFN:Jane Doe\nTEL:1");
    let d = card("UID:a\nFN:Other"); // same UID as b
    let e = card("UID:e\nFN:Unrelated\nTEL:1"); // shared TEL is no reason
    let cards = [
      ("x.vcf", &a),
      ("Jane-Doe.vcf", &b),
      ("y.vcf", &c),
      ("Other.vcf", &d),
      ("Unrelated.vcf", &e),
    ];
    let mut pairs = merge_candidates(&cards);
    pairs.sort();
    assert_eq!(
      pairs,
      [
        (0, 2, "same name"),
        (1, 0, "same name"),
        (1, 2, "same name"),
        (1, 3, "same UID")
      ]
    );
  }

  #[test]
  fn cross_card_duplicates() {
    let a = card("UID:1\nFN:A\nTEL:+43 1 5874321");
    let b = card("UID:1\nFN:B\nTEL:+4315874321");
    let d = duplicates(&[("a.vcf", &a), ("b.vcf", &b)]);
    assert_eq!(d.iter().filter(|x| x.2).count(), 2, "UID clash is an error for both files");
    assert_eq!(d.len(), 4);
  }
}
