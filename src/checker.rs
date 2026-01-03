use anyhow::anyhow;
use std::collections::HashMap;

pub struct VCardDirectoryChecker {
  pub path: std::path::PathBuf,
  pub files: HashMap<String, vobject::Vcard>,
}

impl VCardDirectoryChecker {
  pub fn load(&mut self) -> anyhow::Result<()> {
    for file in self.path.read_dir()? {
      match file {
        Ok(entry) => {
          let filename = entry
            .file_name()
            .into_string()
            .map_err(|e| anyhow!("Filename error {:?}", e))?;
          if entry.metadata()?.is_dir() {
            log::debug!("Skipping directory {filename}");
          } else {
            if filename.ends_with(".vcf") {
              log::debug!("Loading {filename} into vcard directory");
              let component = vobject::parse_component(std::fs::read_to_string(entry.path())?.as_str())?;
              let vcard =
                vobject::Vcard::from_component(component).map_err(|_c| anyhow!("Could not parse to VCard"))?;
              self.files.insert(filename.clone(), vcard);
            }
          }
        }
        Err(_) => {}
      }
    }
    log::info!("Loaded {} files.", self.files.len());
    Ok(())
  }

  pub(crate) fn new(directory: std::path::PathBuf) -> Self {
    Self {
      path: directory,
      files: HashMap::new(),
    }
  }
}
