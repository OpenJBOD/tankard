//! The power-off guard. Fail closed: only an exit 0 within the timeout allows
//! the off. Anything else, including a missing or empty guard, refuses.

use crate::proc::{Outcome, run};
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "power off refused: {}", self.0)
    }
}

pub fn check(argv: Option<&[String]>, timeout: Duration) -> Result<(), Refused> {
    let argv = match argv {
        Some(a) if !a.is_empty() && !a[0].is_empty() => a,
        _ => return Err(Refused("power.off_guard is missing or empty".into())),
    };
    if !std::path::Path::new(&argv[0]).is_absolute() {
        return Err(Refused("power.off_guard[0] is not an absolute path".into()));
    }
    match run(argv, timeout) {
        Outcome::Exit(0, _) => Ok(()),
        Outcome::Exit(c, _) => Err(Refused(format!("guard exited {c}"))),
        Outcome::Signal => Err(Refused("guard killed by a signal".into())),
        Outcome::Timeout => Err(Refused(format!("guard timed out after {timeout:?}"))),
        Outcome::Spawn(e) => Err(Refused(format!("guard did not start: {e}"))),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(s: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), s.into()]
    }
    const T: Duration = Duration::from_secs(5);

    #[test]
    fn only_exit_zero_allows() {
        assert_eq!(check(Some(&sh("exit 0")), T), Ok(()));
        assert!(check(Some(&sh("exit 1")), T).is_err());
        assert!(check(Some(&sh("exit 255")), T).is_err());
    }

    #[test]
    fn leftover_grandchild_neither_hangs_nor_allows_a_timeout() {
        let t = std::time::Instant::now();
        assert!(check(Some(&sh("sleep 600 & sleep 600")), Duration::from_secs(1)).is_err());
        assert!(check(Some(&sh("sleep 600 & exit 0")), Duration::from_secs(1)).is_ok());
        assert!(t.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn signal_timeout_spawn_missing_refuse() {
        assert!(check(Some(&sh("kill -9 $$")), T).is_err());
        assert!(check(Some(&sh("sleep 5")), Duration::from_millis(100)).is_err());
        assert!(check(Some(&["/nonexistent/g".into()]), T).is_err());
        assert!(check(None, T).is_err());
        assert!(check(Some(&[]), T).is_err());
        assert!(check(Some(&["".into()]), T).is_err());
        assert!(check(Some(&["true".into()]), T).is_err());
    }
}
