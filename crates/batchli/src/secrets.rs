//! Values given with `--env`. They may be keys, so the journal and the orders of jobs contain only their names. The
//! values are in one private file for each run, which is deleted when the run has nothing left to do.

use crate::files::{at, write_whole};
use batchli_core::message::Message;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub type Values = Vec<(String, String)>;

pub fn path(root: &Path, run: u64) -> PathBuf {
    root.join("secrets").join(run.to_string())
}

pub fn write(root: &Path, run: u64, values: &[(String, String)]) -> Result<(), String> {
    if values.is_empty() {
        return Ok(());
    }
    let folder = root.join("secrets");
    at(&folder, fs::create_dir_all(&folder))?;
    at(&folder, fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)))?;
    let mut m = Message::new("secrets");
    values.iter().for_each(|(k, v)| m.push("env", format!("{k}={v}")));
    write_whole(&path(root, run), m.encode().as_bytes(), true)
}

pub fn read(path: &Path) -> Result<Values, String> {
    let m = Message::decode(&at(path, fs::read_to_string(path))?)?;
    Ok(m.all("env").filter_map(|e| e.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect())
}

/// Delete the files of all runs that `needed` does not name.
pub fn clean(root: &Path, needed: impl Fn(u64) -> bool) {
    for entry in fs::read_dir(root.join("secrets")).into_iter().flatten().flatten() {
        let run = entry.file_name().to_str().and_then(|n| n.parse().ok());
        if !run.is_some_and(&needed) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;

    #[test]
    fn values_are_private_and_deleted() {
        let f = Folder::new();
        let values = vec![("KEY".to_string(), "a=b\nc".to_string()), ("B".into(), "".into())];
        write(&f.0, 1, &values).unwrap();
        write(&f.0, 2, &values).unwrap();
        write(&f.0, 3, &[]).unwrap();
        assert_eq!(read(&path(&f.0, 1)).unwrap(), values);
        assert!(!path(&f.0, 3).exists());
        assert_eq!(fs::metadata(f.0.join("secrets")).unwrap().permissions().mode() & 0o777, 0o700);
        // Also what a crash left behind.
        fs::write(f.0.join("secrets/.4.99"), "x").unwrap();
        clean(&f.0, |run| run == 2);
        assert!(path(&f.0, 2).exists());
        assert_eq!(fs::read_dir(f.0.join("secrets")).unwrap().count(), 1);
    }
}
