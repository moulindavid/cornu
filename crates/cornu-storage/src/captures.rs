use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{LOCAL_DIR, StorageError, slugify, write_file};

pub const CAPTURES_DIR: &str = "captures";

/// Values captured by responses, kept between runs, one file per environment.
pub type Captures = BTreeMap<String, String>;

pub fn captures_path(root: &Path, environment: Option<&str>) -> PathBuf {
    let name = environment.map_or_else(|| "_no-environment".to_owned(), slugify);
    root.join(LOCAL_DIR)
        .join(CAPTURES_DIR)
        .join(format!("{name}.toml"))
}

/// No file means nothing captured yet.
pub fn load_captures(root: &Path, environment: Option<&str>) -> Result<Captures, StorageError> {
    let path = captures_path(root, environment);
    match fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).map_err(|source| StorageError::Parse { path, source }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Captures::new()),
        Err(source) => Err(StorageError::Io { path, source }),
    }
}

pub fn save_captures(
    root: &Path,
    environment: Option<&str>,
    captures: &Captures,
) -> Result<(), StorageError> {
    let path = captures_path(root, environment);
    let text = toml::to_string(captures).map_err(|source| StorageError::Serialize {
        path: path.clone(),
        source,
    })?;
    write_file(&path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_survive_a_save_and_load_per_environment() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_captures(dir.path(), Some("Dev")).unwrap().is_empty());

        let captures = Captures::from([("token".to_owned(), "t-1".to_owned())]);
        save_captures(dir.path(), Some("Dev"), &captures).unwrap();
        assert_eq!(load_captures(dir.path(), Some("Dev")).unwrap(), captures);
        assert!(load_captures(dir.path(), Some("prod")).unwrap().is_empty());
        assert!(load_captures(dir.path(), None).unwrap().is_empty());
        assert!(
            captures_path(dir.path(), Some("Dev")).ends_with(".cornu/captures/dev.toml"),
            "inside the git-ignored local folder"
        );

        fs::write(captures_path(dir.path(), None), "not = [toml").unwrap();
        assert!(matches!(
            load_captures(dir.path(), None),
            Err(StorageError::Parse { .. })
        ));
    }
}
