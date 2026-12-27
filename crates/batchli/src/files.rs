//! Files that are either complete or absent, and where everything is stored.

use batchli_core::hash::{hash64, item_key};
use batchli_core::state::Run;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Adds the path to an error message.
pub fn at<T>(path: &Path, result: std::io::Result<T>) -> Result<T, String> {
    result.map_err(|e| format!("{}: {e}", path.display()))
}

pub fn sync_folder(folder: &Path) -> Result<(), String> {
    at(folder, File::open(folder).and_then(|f| f.sync_all()))
}

/// Write to a temporary file, then rename. `durable` also survives a power failure.
pub fn write_whole(path: &Path, bytes: &[u8], durable: bool) -> Result<(), String> {
    let folder = path.parent().ok_or("no folder")?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = folder.join(format!(".{name}.{}", std::process::id()));
    let written = (|| {
        let mut file = File::create(&temporary)?;
        file.write_all(bytes)?;
        if durable { file.sync_all() } else { Ok(()) }
    })();
    if let Err(e) = at(path, written).and_then(|()| at(path, fs::rename(&temporary, path))) {
        let _ = fs::remove_file(&temporary);
        return Err(e);
    }
    if durable { sync_folder(folder) } else { Ok(()) }
}

/// At most the last `limit` bytes of a file as text, and whether something was left out.
pub fn tail(path: &Path, limit: u64) -> std::io::Result<(String, bool)> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(limit)))?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok((String::from_utf8_lossy(&bytes).into_owned(), length > limit))
}

/// The disk space of everything in a folder, without following links. A file with several names there counts once.
pub fn disk_size(folder: &Path) -> u64 {
    fn add(folder: &Path, seen: &mut HashSet<(u64, u64)>) -> u64 {
        let entries = fs::read_dir(folder).into_iter().flatten().flatten();
        entries
            .map(|e| match e.metadata() {
                Ok(m) if m.is_dir() => add(&e.path(), seen),
                Ok(m) if m.nlink() > 1 && !seen.insert((m.dev(), m.ino())) => 0,
                Ok(m) => m.blocks() * 512,
                Err(_) => 0,
            })
            .sum()
    }
    add(folder, &mut HashSet::new())
}

/// `<root>/projects/<project>-<hash>/<name>/g<generation>`. The hash tells projects with equal folder names apart.
pub fn run_folder(root: &Path, run: &Run) -> PathBuf {
    let last = run.project.rsplit('/').next().unwrap_or("");
    let last: String = last.chars().map(|c| if c.is_ascii_alphanumeric() || "_-".contains(c) { c } else { '_' }).take(40).collect();
    let hash = hash64(run.project.as_bytes()) as u32;
    root.join("projects").join(format!("{last}-{hash:08x}")).join(&run.name).join(format!("g{}", run.generation))
}

pub fn item_folder(root: &Path, run: &Run, item: u32) -> PathBuf {
    let item = &run.entries[item as usize].item;
    run_folder(root, run).join(item_name(&item.text(), &item.key))
}

/// Characters of the key in the name of a folder.
const KEY_PART: usize = 16;

/// The folder name of an item: its text, so that agents recognize it in a listing and in what grep prints. A part of the
/// key follows when the text alone is not a good name, occurs more than once, or could be such a name of another item.
fn item_name(text: &str, key: &str) -> String {
    let good = |c: char| c.is_ascii_alphanumeric() || "._-=,+".contains(c);
    let plain = !text.is_empty() && text.len() <= 60 && text.chars().all(good) && !text.starts_with(['.', '-']);
    let has_key = text.rsplit_once('_').is_some_and(|(_, k)| k.len() == KEY_PART && k.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    if plain && !has_key && !text.starts_with("log") && !text.starts_with("results") && key == item_key(text, 0) {
        return text.to_string();
    }
    let name: String = text.chars().map(|c| if good(c) { c } else { '_' }).take(60).collect();
    format!("{}_{}", name.trim_start_matches(['.', '-']), &key[..KEY_PART.min(key.len())])
}

pub fn attempt_folder(root: &Path, run: &Run, item: u32, attempt: u32) -> PathBuf {
    item_folder(root, run, item).join(format!("a{attempt}"))
}

#[cfg(test)]
pub mod testing {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// An empty folder that is removed at the end of a test.
    pub struct Folder(pub PathBuf);
    static COUNT: AtomicU32 = AtomicU32::new(0);

    impl Folder {
        #[allow(clippy::new_without_default)]
        pub fn new() -> Self {
            let n = COUNT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("batchli-test-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Folder(path)
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::Folder;
    use super::*;

    #[test]
    fn whole_files_replace_old_ones_and_leave_nothing_behind() {
        let f = Folder::new();
        let path = f.0.join("x");
        for (text, durable) in [("one", false), ("two", true)] {
            write_whole(&path, text.as_bytes(), durable).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 1);
    }

    #[test]
    fn errors_name_the_file() {
        let f = Folder::new();
        let e = write_whole(&f.0.join("none/x"), b"", false).unwrap_err();
        assert!(e.contains("none/x"), "{e}");
    }

    #[test]
    fn items_are_recognized_by_their_folder() {
        for text in ["17", "seed=3", "a.png", "x,y"] {
            assert_eq!(item_name(text, &item_key(text, 0)), text);
        }
        let named = |text: &str, n| item_name(text, &item_key(text, n));
        for (text, start) in [("/data/a b.png", "_data_a_b.png_"), ("..", "_"), ("-x", "x_"), ("", "_"), ("log", "log_"), ("results.tsv", "results.tsv_")] {
            let name = named(text, 0);
            assert!(name.starts_with(start) && name.len() == start.len() + 16, "{name}");
        }
        assert_ne!(named("17", 0), named("17", 1), "a repeated line");
        assert_ne!(named("a b", 0), named("a/b", 0));
        // The name that one item gets is the text of another.
        let taken = named("a b", 0);
        assert!(named(&taken, 0) != taken && named(&taken, 0).starts_with(&taken));
        assert_eq!(named("x_0123456789abcde", 0), "x_0123456789abcde", "one digit less");
        let long = "ä/".repeat(1000);
        assert!(named(&long, 0).len() < 100 && !named(&long, 0).contains('/'));
    }

    #[test]
    fn a_file_with_several_names_takes_its_space_once() {
        let f = Folder::new();
        fs::create_dir(f.0.join("below")).unwrap();
        fs::write(f.0.join("one"), vec![1; 100_000]).unwrap();
        let size = disk_size(&f.0);
        assert!(size >= 100_000);
        for name in ["two", "below/three"] {
            fs::hard_link(f.0.join("one"), f.0.join(name)).unwrap();
        }
        assert_eq!(disk_size(&f.0), size);
        fs::write(f.0.join("other"), vec![1; 100_000]).unwrap();
        assert_eq!(disk_size(&f.0), 2 * size);
    }

    #[test]
    fn tails() {
        let f = Folder::new();
        let path = f.0.join("x");
        fs::write(&path, "0123456789").unwrap();
        assert_eq!(tail(&path, 4).unwrap(), ("6789".into(), true));
        assert_eq!(tail(&path, 10).unwrap(), ("0123456789".into(), false));
        assert!(tail(&f.0.join("none"), 4).is_err());
    }
}
