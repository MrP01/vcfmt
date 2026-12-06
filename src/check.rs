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
      Ok(card) => entries.push(Entry {
        filename,
        original,
        card,
      }),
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

/// Lint (and with `fix`, repair) a directory with the given rules. Returns the number of violations left.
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
  for (file, msg, is_error) in rules::duplicates(&cards)
    .into_iter()
    .filter(|_| rules.contains(&Rule::Duplicates))
  {
    if is_error {
      report(&file, &msg, false);
    } else {
      log::warn!("{file}: note: {msg}");
    }
  }
  let ideal = rules::ideal_filenames(&cards);

  for ((e, target), changed) in entries.iter().zip(ideal).zip(changed) {
    let formatted = vcard::format(&e.card);
    let unformatted = rules.contains(&Rule::Format) && formatted != e.original;
    if fix && (changed || unformatted) {
      write_atomic(&dir.join(&e.filename), &formatted)?;
    }
    if unformatted {
      report(&e.filename, "not canonically formatted", fix);
    }
    if rules.contains(&Rule::Filename) && target != e.filename {
      let renamed =
        fix && !dir.join(&target).exists() && std::fs::rename(dir.join(&e.filename), dir.join(&target)).is_ok();
      report(&e.filename, &format!("should be named {target}"), renamed);
    }
  }
  log::info!("Checked {} files, {remaining} violations left.", entries.len() + errors.len());
  Ok(remaining)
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
    let mut names: Vec<_> = std::fs::read_dir(&dir)
      .unwrap()
      .map(|e| e.unwrap().file_name().into_string().unwrap())
      .collect();
    names.sort();
    assert_eq!(names, ["Anna-Huber.vcf", "Dr-John-O,-Smith.vcf", "Jürgen-Müller.vcf"]);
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
