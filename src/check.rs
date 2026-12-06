use crate::ical;
use crate::rules::{self, Confirm, Rule};
use crate::vcard::{self, Card};
use phonenumber::country;
use std::path::Path;

pub struct Entry {
  pub filename: String,
  pub original: String,
  pub card: Card,
}

/// Load all `*.vcf` files in `dir`. Unparseable files are returned as (filename, error).
pub fn load(dir: &Path) -> anyhow::Result<(Vec<Entry>, Vec<(String, String)>)> {
  let (mut entries, mut errors) = (vec![], vec![]);
  for e in dir.read_dir()? {
    let e = e?;
    let filename = e.file_name().to_string_lossy().into_owned();
    if !filename.ends_with(".vcf") || !e.file_type()?.is_file() {
      continue;
    }
    let original = std::fs::read_to_string(e.path())?;
    match vcard::parse(&original) {
      Ok(card) => entries.push(Entry { filename, original, card }),
      Err(err) => errors.push((filename, err.to_string())),
    }
  }
  entries.sort_by(|a, b| a.filename.cmp(&b.filename));
  Ok((entries, errors))
}

/// Write via temp file + rename so a crash never leaves a half-written card.
pub fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
  let tmp = path.with_file_name(format!(".{}.tmp", path.file_name().unwrap().to_string_lossy()));
  std::fs::write(&tmp, content)?;
  std::fs::rename(tmp, path)
}

/// Remove `file`'s directory below `dir` if it is now empty (an event moved to another year).
pub fn prune(dir: &Path, file: &str) {
  if let Some(parent) = dir.join(file).parent().filter(|p| *p != dir) {
    let _ = std::fs::remove_dir(parent); // fails, as it should, when not empty
  }
}

/// Lint (and with `fix`, repair) a directory with the given rules: `*.vcf` files in it, `*.ics` files below it.
/// Returns the number of violations left.
/// Fixed files are always written in canonical format, even when `Rule::Format` is not selected.
pub fn run(dir: &Path, rules: &[Rule], fix: bool, region: country::Id, confirm: &mut Confirm) -> anyhow::Result<usize> {
  let (mut entries, errors) = load(dir)?;
  let mut remaining = 0;
  let mut report = |file: &str, msg: &str, fixed: bool| {
    if fixed {
      log::info!("{file}: fixed: {msg}");
    } else {
      log::warn!("{file}: {msg}");
      remaining += 1;
    }
  };
  for (file, err) in &errors {
    report(file, &format!("cannot parse: {err}"), false);
  }

  let mut changed = vec![false; entries.len()];
  for (e, changed) in entries.iter_mut().zip(changed.iter_mut()) {
    for f in rules::check_card(&mut e.card, rules, fix, region, confirm) {
      *changed |= f.fixed;
      report(&e.filename, &f.message, f.fixed);
    }
  }

  if fix && rules.contains(&Rule::Duplicates) {
    let cards: Vec<(&str, &Card)> = entries.iter().map(|e| (e.filename.as_str(), &e.card)).collect();
    let mut gone = vec![false; entries.len()];
    for (k, o, why) in rules::merge_candidates(&cards) {
      let (keeper, other) = (&entries[k].filename, &entries[o].filename);
      if gone[k] || gone[o] || !confirm(&format!("{other} and {keeper} ({why}): merge {other} into {keeper}?")) {
        continue;
      }
      let other_card = entries[o].card.clone();
      let (keeper, other) = (keeper.clone(), other.clone());
      for msg in rules::merge(&mut entries[k].card, other_card) {
        log::warn!("{keeper}: kept own value, dropped {msg} from {other}");
      }
      rules::check_card(&mut entries[k].card, &[Rule::DuplicateTel, Rule::DuplicateEmail], true, region, &mut |_| {
        false
      });
      // Keeper first: a crash in between must not lose the other card's data.
      write_atomic(&dir.join(&keeper), &vcard::format(&entries[k].card))?;
      std::fs::remove_file(dir.join(&other))?;
      report(&other, &format!("merged into {keeper}"), true);
      (gone[o], changed[k]) = (true, true);
    }
    let mut keep = gone.iter().map(|g| !g);
    entries.retain(|_| keep.next().unwrap());
    let mut keep = gone.iter().map(|g| !g);
    changed.retain(|_| keep.next().unwrap());
  }

  let cards: Vec<(&str, &Card)> = entries.iter().map(|e| (e.filename.as_str(), &e.card)).collect();
  for (file, msg, is_error) in rules::duplicates(&cards).into_iter().filter(|_| rules.contains(&Rule::Duplicates)) {
    if is_error {
      report(&file, &msg, false);
    } else {
      log::warn!("{file}: note: {msg}");
    }
  }
  let ideal = rules::ideal_filenames(&cards, cards.iter().map(|(_, c)| rules::card_name(c)).collect(), "vcf");
  let done =
    entries.iter().zip(ideal).zip(changed).map(|((e, target), changed)| (e, vcard::format(&e.card), target, changed));
  write_and_rename(dir, done.collect(), rules, fix, &mut report)?;
  let files = entries.len() + errors.len() + run_calendars(dir, rules, fix, &mut report)?;
  log::info!("Checked {files} files, {remaining} violations left.");
  Ok(remaining)
}

type Report<'a> = dyn FnMut(&str, &str, bool) + 'a;

/// Last step of a check: per file (entry, formatted content, ideal name, changed by a fix), write and rename.
fn write_and_rename(
  dir: &Path,
  files: Vec<(&Entry, String, String, bool)>,
  rules: &[Rule],
  fix: bool,
  report: &mut Report,
) -> anyhow::Result<()> {
  for (e, formatted, target, changed) in files {
    let unformatted = rules.contains(&Rule::Format) && formatted != e.original;
    if fix && (changed || unformatted) {
      write_atomic(&dir.join(&e.filename), &formatted)?;
    }
    if unformatted {
      report(&e.filename, "not canonically formatted", fix);
    }
    if rules.contains(&Rule::Filename) && target != e.filename {
      let (from, to) = (dir.join(&e.filename), dir.join(&target));
      let renamed = fix
        && !to.exists()
        && std::fs::create_dir_all(to.parent().unwrap()).is_ok()
        && std::fs::rename(from, to).is_ok();
      if renamed {
        prune(dir, &e.filename);
      }
      report(&e.filename, &format!("should be named {target}"), renamed);
    }
  }
  Ok(())
}

/// The calendar half of `run`. Returns the number of files checked.
fn run_calendars(dir: &Path, rules: &[Rule], fix: bool, report: &mut Report) -> anyhow::Result<usize> {
  let (entries, errors) = ical::load(dir)?;
  for (file, err) in &errors {
    report(file, &format!("cannot parse: {err}"), false);
  }
  let mut cals: Vec<ical::Component> =
    entries.iter().map(|e| ical::parse(&e.original)).collect::<anyhow::Result<_>>()?;
  let mut changed = vec![false; cals.len()];
  for ((e, cal), changed) in entries.iter().zip(&mut cals).zip(&mut changed) {
    for f in rules::check_calendar(cal, rules, fix) {
      *changed |= f.fixed;
      report(&e.filename, &f.message, f.fixed);
    }
  }
  let fields: Vec<Card> = cals.iter().map(ical::fields).collect();
  let named: Vec<(&str, &Card)> = entries.iter().zip(&fields).map(|(e, f)| (e.filename.as_str(), f)).collect();
  if rules.contains(&Rule::Duplicates) {
    for (file, msg, _) in rules::duplicates(&named) {
      report(&file, &msg, false); // only UIDs can collide: no FN, TEL or EMAIL in events
    }
  }
  let ideal = rules::ideal_filenames(&named, cals.iter().map(ical::base_name).collect(), "ics");
  let done = entries.iter().zip(&cals).zip(ideal).zip(changed);
  let done = done.map(|(((e, cal), target), changed)| (e, ical::format(cal), target, changed)).collect();
  write_and_rename(dir, done, rules, fix, report)?;
  Ok(entries.len() + errors.len())
}

#[cfg(test)]
pub mod tests {
  use super::*;

  pub fn temp_dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("vcfmt-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
  }

  #[test]
  fn fix_then_check_is_clean() {
    let dir = temp_dir("check");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for f in std::fs::read_dir(fixtures).unwrap() {
      let f = f.unwrap();
      std::fs::copy(f.path(), dir.join(f.file_name())).unwrap();
    }
    let all = Rule::all();
    assert!(run(&dir, all, false, country::Id::AT, &mut |_| true).unwrap() > 0);
    // fixing only emails touches only the file with a bad email
    run(&dir, &[Rule::Email], true, country::Id::AT, &mut |_| true).unwrap();
    assert_eq!(run(&dir, &[Rule::Email], false, country::Id::AT, &mut |_| panic!()).unwrap(), 0);
    assert!(run(&dir, &[Rule::Phone], false, country::Id::AT, &mut |_| panic!()).unwrap() > 0);
    run(&dir, all, true, country::Id::AT, &mut |_| true).unwrap();
    assert_eq!(run(&dir, all, false, country::Id::AT, &mut |_| panic!()).unwrap(), 0);
    let mut names: Vec<_> =
      std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["Anna-Huber.vcf", "Dr-John-O,-Smith.vcf", "Jürgen-Müller.vcf"]);
    std::fs::remove_dir_all(dir).unwrap();
  }

  #[test]
  fn calendars_are_formatted_renamed_and_linted() {
    let dir = temp_dir("check-ics");
    let cal = |body: &str| format!("BEGIN:VCALENDAR\r\nPRODID:x\r\nVERSION:2.0\r\n{body}END:VCALENDAR\r\n");
    std::fs::write(
      dir.join("abc.ics"),
      cal("BEGIN:VEVENT\r\nSUMMARY:Ski trip\r\nDTSTART;VALUE=DATE:20270210\r\nDTEND;VALUE=DATE:20270208\r\nEND:VEVENT\r\n"),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("2020/.git")).unwrap();
    std::fs::write(dir.join("2020/.git/ignored.ics"), "not a calendar").unwrap();
    std::fs::write(
      dir.join("2020/old-name.ics"),
      cal("BEGIN:VEVENT\r\nUID:u2\r\nDTSTART;TZID=Europe/Vienna:20270301T090000\r\nSUMMARY:Dentist\r\nEND:VEVENT\r\n"),
    )
    .unwrap();
    let all = Rule::all();
    assert_eq!(
      run(&dir, all, false, country::Id::AT, &mut |_| panic!()).unwrap(),
      7,
      "format x2, name x2, UID, dates, TZ"
    );
    run(&dir, all, true, country::Id::AT, &mut |_| panic!()).unwrap();
    assert_eq!(run(&dir, all, false, country::Id::AT, &mut |_| panic!()).unwrap(), 2, "dates and TZ need a human");
    let files: Vec<_> = ical::load(&dir).unwrap().0.into_iter().map(|e| e.filename).collect();
    assert_eq!(files, ["2027/2027-02-10-Ski-trip.ics", "2027/2027-03-01-Dentist.ics"]);
    assert!(!dir.join("2020/old-name.ics").exists() && dir.join("2020/.git").exists(), "dot-dirs are left alone");
    let ski = std::fs::read_to_string(dir.join("2027/2027-02-10-Ski-trip.ics")).unwrap();
    assert!(ski.starts_with("BEGIN:VCALENDAR\nVERSION:2.0\nPRODID:x\nBEGIN:VEVENT\nUID:"), "{ski}");
    std::fs::remove_dir_all(dir).unwrap();
  }

  #[test]
  fn fix_merges_after_asking() {
    let dir = temp_dir("merge");
    std::fs::write(
      dir.join("Jane-Doe.vcf"),
      "BEGIN:VCARD\nVERSION:3.0\nUID:1\nFN:Jane Doe\nTEL:+43 664 1234567\nEND:VCARD\n",
    )
    .unwrap();
    std::fs::write(
      dir.join("jd.vcf"),
      "BEGIN:VCARD\nVERSION:3.0\nUID:2\nFN:Jane Doe\nTEL:+43 664 1234567\nEMAIL:j@x.org\nEND:VCARD\n",
    )
    .unwrap();
    let rules = [Rule::Duplicates];
    run(&dir, &rules, true, country::Id::AT, &mut |_| false).unwrap();
    assert!(dir.join("jd.vcf").exists(), "declined: nothing merged");
    run(&dir, &rules, true, country::Id::AT, &mut |_| true).unwrap();
    assert!(!dir.join("jd.vcf").exists());
    let merged = vcard::parse(&std::fs::read_to_string(dir.join("Jane-Doe.vcf")).unwrap()).unwrap();
    assert_eq!((merged.uid(), merged.get("EMAIL")), (Some("1"), Some("j@x.org")));
    assert_eq!(merged.props.iter().filter(|p| p.name == "TEL").count(), 1);
    assert_eq!(run(&dir, &rules, false, country::Id::AT, &mut |_| panic!()).unwrap(), 0);
    std::fs::remove_dir_all(dir).unwrap();
  }
}
