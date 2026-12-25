//! A job wakes the service when it ends, so that the next one starts at once. Without this the service would notice it in
//! its next round, a quarter of a second later, so a message that is lost costs a little time and nothing else.

use crate::files::at;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};

pub fn path(root: &Path) -> PathBuf {
    root.join("wake")
}

pub fn open(root: &Path) -> Result<UnixDatagram, String> {
    let path = path(root);
    // Left by an earlier service. The storage folder is locked, so no other one listens there.
    let _ = std::fs::remove_file(&path);
    at(&path, UnixDatagram::bind(&path))
}

pub fn wake(path: &Path) {
    // It must not wait: when the queue is full, the service is about to look anyway.
    let _ = UnixDatagram::unbound().and_then(|s| s.set_nonblocking(true).and_then(|()| s.send_to(b"!", path)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;

    #[test]
    fn waking_works_again_after_a_restart_and_never_blocks() {
        let f = Folder::new();
        wake(&path(&f.0));
        drop(open(&f.0).unwrap());
        wake(&path(&f.0));
        let socket = open(&f.0).unwrap();
        // More than any queue holds.
        (0..5000).for_each(|_| wake(&path(&f.0)));
        assert_eq!(socket.recv(&mut [0; 8]).unwrap(), 1);
    }
}
