//! Tell systemd that the service is ready and still works. If it hears nothing for a while, it starts the service again.

use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};

fn send(to: &str, text: &str) -> std::io::Result<()> {
    let address = match to.strip_prefix('@') {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None => SocketAddr::from_pathname(to)?,
    };
    let socket = UnixDatagram::unbound()?;
    // The service must never wait for the one that watches it.
    socket.set_nonblocking(true)?;
    socket.send_to_addr(text.as_bytes(), &address).map(drop)
}

fn tell(text: &str) {
    if let Some(to) = std::env::var_os("NOTIFY_SOCKET").and_then(|s| s.into_string().ok()) {
        let _ = send(&to, text);
    }
}

pub fn ready() {
    tell("READY=1");
}

/// Only the main loop, and what it waits for, may call this. Another thread would hide that the loop hangs.
pub fn works() {
    tell("WATCHDOG=1");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;

    #[test]
    fn a_message_arrives_and_a_missing_or_full_socket_does_no_harm() {
        let f = Folder::new();
        let path = f.0.join("n");
        assert!(send(path.to_str().unwrap(), "x").is_err());
        let socket = UnixDatagram::bind(&path).unwrap();
        (0..5000).for_each(|_| drop(send(path.to_str().unwrap(), "WATCHDOG=1")));
        let mut buffer = [0; 32];
        let n = socket.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..n], b"WATCHDOG=1");
    }
}
