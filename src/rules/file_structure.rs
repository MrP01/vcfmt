use crate::rules::PerContactRule;
use anyhow::anyhow;
use vobject::{Property, Vcard, vcard::Tel};

pub struct PhoneFormatRule {}
impl PerContactRule for PhoneFormatRule {
  fn apply(
    _directory: &std::path::PathBuf,
    filename: &String,
    contact: &mut Vcard,
    apply_fix: bool,
  ) -> anyhow::Result<bool> {
    let full_name = contact.fullname().first().ok_or(anyhow!("No full name"))?.raw().clone();
    let mut modified_numbers = contact.tel();
    let mut change_made = false;
    for number in modified_numbers.iter_mut() {
      let phone_number = phonenumber::parse(None, number.raw().clone())?;
      if !phone_number.is_valid() {
        log::warn!("Invalid phone number of {full_name} in file {filename}");
      }
      let ideal_number = phone_number.format().mode(phonenumber::Mode::International).to_string();
      if *number.raw() != ideal_number.clone() {
        log::warn!(
          "{} of {full_name} should be {ideal_number} instead of {} in file {filename}",
          number.params().get("TYPE").unwrap_or(&"(--)".to_string()),
          number.raw().clone()
        );
        if apply_fix {
          *number = Tel::new(ideal_number, number.params().clone());
          change_made = true;
        }
      }
    }
    if apply_fix && change_made {
      let mut modified = contact.clone();
      // modified.set(Property::new("REV", "1"));
      modified.remove("TEL"); // removes all properties of this name
      for number in modified_numbers {
        let mut prop = Property::new("TEL".to_owned(), number.raw());
        prop.params = number.params().clone();
        modified.push(prop);
      }
      *contact = Vcard::from_component(modified).map_err(|_c| anyhow!("Cannot convert to vcard"))?;
    }
    Ok(change_made)
  }
}

#[allow(unused)]
pub struct FilenameRule {}
impl PerContactRule for FilenameRule {
  fn apply(
    directory: &std::path::PathBuf,
    filename: &String,
    contact: &mut Vcard,
    apply_fix: bool,
  ) -> Result<bool, anyhow::Error> {
    let full_name = contact.fullname().first().ok_or(anyhow!("No full name"))?.raw().clone();
    let dashed_full_name = full_name.trim().replace(" ", "-").replace(".", "").replace("/", "-");
    // let uid = contact.uid().ok_or(anyhow!("No UID"))?.raw().clone();
    let ideal_filename = format!("{dashed_full_name}.vcf");
    let mut change_made = false;
    if *filename != ideal_filename && !ideal_filename.contains("@") {
      log::warn!("Filename of {filename} should be {ideal_filename}");
      if apply_fix && !directory.join(ideal_filename.clone()).exists() {
        std::fs::rename(directory.join(filename.clone()), directory.join(ideal_filename.clone()))?;
        change_made = true;
      }
    }
    Ok(change_made)
  }
}
