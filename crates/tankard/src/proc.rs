//! Run a child process with a deadline, std only.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Exit(i32, String),
    Signal,
    Timeout,
    Spawn(String),
}

/// Failure is ignored: ESRCH (group already gone) is the normal case.
fn kill_group(pid: u32) {
    let _ = Command::new("/bin/sh")
        .args(["-c", &format!("kill -s KILL -- -{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Run `argv` in its own process group. The deadline bounds the whole call;
/// the group is killed on exit and at the deadline.
pub fn run(argv: &[String], timeout: Duration) -> Outcome {
    let Some((prog, args)) = argv.split_first() else {
        return Outcome::Spawn("empty argv".into());
    };
    let mut cmd = Command::new(prog);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome::Spawn(format!("{prog}: {e}")),
    };
    let pid = child.id();
    let mut out = child.stdout.take();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(o) = out.as_mut() {
            let _ = o.read_to_end(&mut buf);
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() >= deadline => break None,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                kill_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                return Outcome::Spawn(format!("{prog}: {e}"));
            }
        }
    };
    kill_group(pid);
    let Some(st) = status else {
        let _ = child.kill();
        let _ = child.wait();
        return Outcome::Timeout;
    };
    let Ok(stdout) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
        return Outcome::Timeout;
    };
    match st.code() {
        Some(c) => Outcome::Exit(c, stdout),
        None => Outcome::Signal,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }

    #[test]
    fn exit_codes_and_stdout() {
        assert_eq!(
            run(&sh("echo hi; exit 3"), Duration::from_secs(5)),
            Outcome::Exit(3, "hi\n".into())
        );
    }

    fn bounded(script: &str, secs: u64) -> (Outcome, Duration) {
        let t = Instant::now();
        let o = run(&sh(script), Duration::from_secs(secs));
        (o, t.elapsed())
    }

    #[test]
    fn grandchild_cannot_hang_the_call() {
        let (o, d) = bounded("sleep 600 & exit 0", 2);
        assert!(matches!(o, Outcome::Exit(0, _)), "{o:?}");
        assert!(d < Duration::from_secs(4), "took {d:?}");
        let (o, d) = bounded("sleep 600 & sleep 600", 1);
        assert_eq!(o, Outcome::Timeout);
        assert!(d < Duration::from_secs(3), "took {d:?}");
    }

    #[test]
    fn signal_timeout_spawn() {
        assert_eq!(
            run(&sh("kill -9 $$"), Duration::from_secs(5)),
            Outcome::Signal
        );
        assert_eq!(
            run(&sh("sleep 5"), Duration::from_millis(100)),
            Outcome::Timeout
        );
        assert!(matches!(
            run(&["/nonexistent/x".into()], Duration::from_secs(1)),
            Outcome::Spawn(_)
        ));
        assert!(matches!(
            run(&[], Duration::from_secs(1)),
            Outcome::Spawn(_)
        ));
    }
}
