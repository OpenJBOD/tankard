//! sd_notify on std's UnixDatagram, no crate. A no-op without NOTIFY_SOCKET.

use std::io;

/// Send one notification line (for example `READY=1` or `WATCHDOG=1`).
#[cfg(unix)]
pub fn notify(msg: &str) -> io::Result<()> {
    match std::env::var("NOTIFY_SOCKET") {
        Ok(path) => notify_to(&path, msg),
        Err(_) => Ok(()),
    }
}

#[cfg(not(unix))]
pub fn notify(_msg: &str) -> io::Result<()> {
    Ok(())
}

/// Send to an explicit socket path. A leading `@` is an abstract socket.
#[cfg(unix)]
pub fn notify_to(path: &str, msg: &str) -> io::Result<()> {
    use std::os::unix::net::UnixDatagram;
    let sock = UnixDatagram::unbound()?;
    if let Some(name) = path.strip_prefix('@') {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
            sock.connect_addr(&addr)?;
            sock.send(msg.as_bytes())?;
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            return Err(io::Error::other("abstract sockets are Linux only"));
        }
    }
    sock.send_to(msg.as_bytes(), path)?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn delivers_datagram() {
        let dir = std::env::temp_dir().join(format!("tankard-notify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notify.sock");
        let rx = UnixDatagram::bind(&path).unwrap();
        notify_to(path.to_str().unwrap(), "READY=1").unwrap();
        let mut buf = [0u8; 32];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
