use vobject::Vcard;

use crate::checker::VCardDirectoryChecker;

pub mod file_structure;

pub trait PerContactRule {
  fn apply(
    directory: &std::path::PathBuf,
    filename: &String,
    contact: &mut Vcard,
    apply_fix: bool,
  ) -> anyhow::Result<bool>;
}

#[allow(unused)]
pub trait ForAllRule {
  fn apply(checker: &VCardDirectoryChecker, apply_fix: bool) -> anyhow::Result<bool>;
}
