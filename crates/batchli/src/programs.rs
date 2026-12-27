//! The service keeps its own copy of each program version, so that a rebuild changes nothing that is queued.

use crate::files::{at, sync_folder};
use batchli_core::hash::Hash128;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Program {
    pub stored: Option<String>,
    pub hash: Option<String>,
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Find the program and copy it if it is a compiled one that was named by its path. Scripts and programs of the system
/// run where they are: scripts often look for files beside themselves.
pub fn store(root: &Path, program: &str, directory: &Path, search: &str) -> Result<Program, String> {
    if !program.contains('/') {
        let found = search.split(':').filter(|d| !d.is_empty()).any(|d| is_executable(&Path::new(d).join(program)));
        let shell_word = ["cd", "source", "export", "."].contains(&program);
        return if found {
            Ok(Program::default())
        } else if shell_word {
            Err(format!("{program:?} is a word of the shell, not a program. Quote the whole line: batchli run '{program} ... && ./prog'"))
        } else if directory.join(program).is_file() {
            Err(format!("there is no program {program:?} in PATH. For a file here write ./{program}"))
        } else {
            Err(format!("there is no program {program:?} in PATH"))
        };
    }
    let path = directory.join(program);
    let mut file = at(&path, File::open(&path))?;
    if !is_executable(&path) {
        return Err(format!("{} is not executable", path.display()));
    }
    let mut bytes = Vec::new();
    at(&path, file.read_to_end(&mut bytes))?;
    let mut hash = Hash128::default();
    hash.update(&bytes);
    let hash = format!("{:032x}", hash.0);
    if !bytes.starts_with(b"\x7fELF") {
        return Ok(Program { stored: None, hash: Some(hash) });
    }
    let folder = root.join("programs").join(&hash);
    let name = path.file_name().unwrap_or_default();
    let target = folder.join(name);
    if !is_executable(&target) {
        at(&folder, fs::create_dir_all(&folder))?;
        write_program(&folder, &target, &bytes)?;
    }
    let stored = target.to_str().ok_or("the path of the program is not UTF-8")?.to_string();
    Ok(Program { stored: Some(stored), hash: Some(hash) })
}

fn write_program(folder: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    let temporary: PathBuf = folder.join(".new");
    let mut file = at(&temporary, File::create(&temporary))?;
    at(&temporary, file.write_all(bytes))?;
    at(&temporary, file.set_permissions(fs::Permissions::from_mode(0o755)))?;
    at(&temporary, file.sync_all())?;
    drop(file);
    at(target, fs::rename(&temporary, target))?;
    sync_folder(folder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;

    fn write(path: &Path, bytes: &[u8], mode: u32) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_compiled_program_is_copied_and_a_rebuild_changes_nothing() {
        let f = Folder::new();
        write(&f.0.join("g"), b"\x7fELF one", 0o755);
        let one = store(&f.0, "./g", &f.0, "").unwrap();
        write(&f.0.join("g"), b"\x7fELF two", 0o755);
        let two = store(&f.0, "./g", &f.0, "").unwrap();
        assert_ne!(one.hash, two.hash);
        let copy = PathBuf::from(one.stored.unwrap());
        assert_eq!(fs::read(&copy).unwrap(), b"\x7fELF one");
        assert!(is_executable(&copy) && copy.ends_with("g"));
    }

    #[test]
    fn the_same_version_is_kept_once() {
        let f = Folder::new();
        write(&f.0.join("g"), b"\x7fELF one", 0o755);
        assert_eq!(store(&f.0, "./g", &f.0, "").unwrap(), store(&f.0, "./g", &f.0, "").unwrap());
        assert_eq!(fs::read_dir(f.0.join("programs")).unwrap().count(), 1);
    }

    #[test]
    fn a_script_stays_where_it_is() {
        let f = Folder::new();
        write(&f.0.join("s.sh"), b"#!/bin/sh\n", 0o755);
        let p = store(&f.0, "./s.sh", &f.0, "").unwrap();
        assert!(p.stored.is_none() && p.hash.is_some());
    }

    #[test]
    fn problems_are_told_at_submission() {
        let f = Folder::new();
        write(&f.0.join("plain"), b"x", 0o644);
        assert!(store(&f.0, "./plain", &f.0, "").unwrap_err().contains("not executable"));
        assert!(store(&f.0, "./none", &f.0, "").unwrap_err().contains("none"));
        assert!(store(&f.0, "plain", &f.0, "/usr/bin:/bin").unwrap_err().contains("./plain"));
        assert!(store(&f.0, "no-such-program", &f.0, "/usr/bin:/bin").is_err());
        for word in ["cd", "source", "export", "."] {
            // Some systems have a program with this name, but not in this folder.
            let e = store(&f.0, word, &f.0, f.0.to_str().unwrap()).unwrap_err();
            assert!(e.contains("word of the shell") && !e.contains(&format!("./{word}")), "{e}");
        }
        assert_eq!(store(&f.0, "sh", &f.0, "/usr/bin:/bin").unwrap(), Program::default());
    }
}
