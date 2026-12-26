//! The /metrics listener of the real daemon.
#![cfg(unix)]

mod common;
use common::{Rig, Running, http, scrape, series};
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixDatagram;
use std::process::Command;
use std::time::{Duration, Instant};

fn rig() -> Rig {
    let r = Rig::new("a", "tok-a");
    r.drive("ata-D1", Some(&Rig::temp_json(30)));
    r
}

#[test]
fn a_scrape_is_the_textfile_byte_for_byte() {
    let r = rig();
    let (d, addr) = r.spawn_listening(&format!("dir = \"{}\"\n", r.prom.display()));
    let file = r.wait_prom(15, |t| t.contains("tankard_drive_temp_celsius"));
    let (head, body) = scrape(addr);
    drop(d);
    assert_eq!(body, file);
    for want in [
        "Content-Type: text/plain; version=0.0.4; charset=utf-8".to_owned(),
        format!("Content-Length: {}", body.len()),
        "Connection: close".to_owned(),
    ] {
        assert!(head.lines().any(|l| l == want), "{want}: {head}");
    }
}

#[test]
fn works_with_no_metrics_dir() {
    let r = rig();
    let (d, addr) = r.spawn_listening("");
    let (_, body) = scrape(addr);
    drop(d);
    assert_eq!(series(&body, "tankard_up").as_deref(), Some("1"));
    assert_eq!(std::fs::read_dir(&r.prom).unwrap().count(), 0);
    assert!(r.mock.writes().is_empty());
    assert!(!r.daemon_log().contains("write failed"));
}

#[test]
fn unavailable_until_the_first_poll_ends() {
    let r = rig();
    // The first poll waits 5 s for the drives.
    r.slow_smartctl(20);
    let (d, addr) = r.spawn_listening("");
    let (head, body) = http(addr, "GET", "/metrics");
    assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
    assert_eq!(body, "");
    let (_, body) = scrape(addr);
    drop(d);
    assert!(series(&body, "tankard_up").is_some());
}

#[test]
fn other_paths_and_methods_are_refused() {
    let r = rig();
    let (d, addr) = r.spawn_listening("");
    scrape(addr);
    let head = |method, path| http(addr, method, path).0;
    for path in ["/", "/metrics/", "/metricsx"] {
        assert!(head("GET", path).starts_with("HTTP/1.1 404 "), "{path}");
    }
    for method in ["POST", "HEAD", "DELETE"] {
        let h = head(method, "/metrics");
        assert!(h.starts_with("HTTP/1.1 405 "), "{method}: {h}");
        assert!(h.lines().any(|l| l == "Allow: GET"), "{h}");
    }
    assert!(head("GET", "/metrics?x=1").starts_with("HTTP/1.1 200 "));
    drop(d);
}

#[test]
fn an_oversized_or_broken_request_drops_that_connection_only() {
    let r = rig();
    let (d, addr) = r.spawn_listening("");
    scrape(addr);
    for junk in [&b"\xff\xfe\r\n\r\n"[..], &[b'a'; 20_000], b"GET /metr"] {
        let mut s = TcpStream::connect(addr).unwrap();
        let _ = s.write_all(junk);
        drop(s);
        scrape(addr);
    }
    drop(d);
}

#[test]
fn an_endless_request_head_is_cut_off_at_the_cap() {
    let r = rig();
    let (d, addr) = r.spawn_listening("");
    scrape(addr);
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let start = Instant::now();
    let mut sent = 0;
    while start.elapsed() < Duration::from_secs(5) && s.write_all(&[b'a'; 4096]).is_ok() {
        sent += 4096;
        std::thread::sleep(Duration::from_millis(5));
    }
    let took = start.elapsed();
    drop(d);
    assert!(took < Duration::from_secs(1), "{sent} bytes in {took:?}");
}

/// Sends a byte every 200 ms, until the server drops it or 8 s are over.
fn dribble(addr: SocketAddr) -> std::thread::JoinHandle<Duration> {
    let mut s = TcpStream::connect(addr).unwrap();
    std::thread::spawn(move || {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(8) && s.write_all(b"a").is_ok() {
            std::thread::sleep(Duration::from_millis(200));
        }
        start.elapsed()
    })
}

#[test]
fn slow_clients_hold_up_neither_the_poll_nor_the_next_scrape() {
    let r = rig();
    let first = Instant::now();
    let (d, addr) = r.spawn_listening("");
    scrape(addr);
    let polls = || {
        let log = r.mock.log();
        log.iter().filter(|l| l.path == "/api/status").count()
    };
    assert_eq!(polls(), 1);

    let held = |what: &str| {
        // Let the listener accept the slow client first.
        std::thread::sleep(Duration::from_millis(100));
        let start = Instant::now();
        scrape(addr);
        let took = start.elapsed();
        assert!(took > Duration::from_secs(1), "{what} was not in the way");
        assert!(took < Duration::from_secs(4), "{what} held it for {took:?}");
    };
    let idle = TcpStream::connect(addr).unwrap();
    held("an idle client");
    drop(idle);
    let slow = dribble(addr);
    held("a dribbling client");
    assert!(slow.join().unwrap() < Duration::from_secs(5));

    // Keep the listener busy until the next poll, due 10 s after the first.
    let mut busy = Vec::new();
    while polls() < 2 {
        assert!(
            first.elapsed() < Duration::from_secs(13),
            "the poll is late"
        );
        busy.push(TcpStream::connect(addr).unwrap());
        std::thread::sleep(Duration::from_millis(250));
    }
    drop(d);
}

#[test]
fn a_port_in_use_exits_before_ready() {
    let r = rig();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap();
    r.set_metrics(&format!("listen = \"{addr}\"\n"));
    let rx = UnixDatagram::bind(&r.notify).unwrap();
    rx.set_nonblocking(true).unwrap();
    let child = r
        .command(&["run"])
        .env("NOTIFY_SOCKET", &r.notify)
        .stderr(r.log_file())
        .spawn();
    let mut d = Running(child.unwrap());
    let end = Instant::now() + Duration::from_secs(10);
    while d.0.try_wait().unwrap().is_none() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let exit = d.0.try_wait().unwrap();
    drop(d);
    let log = r.daemon_log();
    assert_eq!(exit.and_then(|e| e.code()), Some(1), "{log}");
    assert!(log.contains(&format!("metrics.listen {addr}")), "{log}");
    assert!(rx.recv(&mut [0u8; 64]).is_err(), "notified before exit");
    assert!(r.mock.log().is_empty(), "board contacted");
}

#[test]
fn a_failing_accept_is_logged_once_and_the_daemon_lives() {
    let r = rig();
    r.set_metrics("listen = \"127.0.0.1:0\"\n");
    // Four descriptors: the standard three and the listener, so accept gets none.
    let child = Command::new("/bin/sh")
        .args(["-c", "ulimit -n 4; exec \"$0\" -c \"$1\" run"])
        .args([common::BIN, r.cfg.to_str().unwrap()])
        .env("CREDENTIALS_DIRECTORY", &r.cred)
        .env_remove("NOTIFY_SOCKET")
        .stderr(r.log_file())
        .spawn();
    let mut d = Running(child.unwrap());
    let _client = TcpStream::connect(r.listen_addr()).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    let alive = d.0.try_wait().unwrap().is_none();
    drop(d);
    let log = r.daemon_log();
    assert!(alive, "{log}");
    assert_eq!(log.matches("metrics accept failed").count(), 1, "{log}");
}
