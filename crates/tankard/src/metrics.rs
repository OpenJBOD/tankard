//! Prometheus textfile output, one file per instance, label `tank="<name>"`
//! on every series. Writes are atomic (temp file plus rename).

use crate::client::Status;
use std::io;
use std::path::Path;

/// Render the textfile body. `now` is unix seconds, `status` is None when the
/// board could not be read.
pub fn render(tank: &str, now: u64, status: Option<&Status>) -> String {
    let mut o = String::new();
    let mut g = |name: &str, help: &str, val: String| {
        o.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} gauge\n{name}{{tank=\"{tank}\"}} {val}\n"
        ));
    };
    g(
        "openjbod_up",
        "1 when the last poll of the board succeeded.",
        u8::from(status.is_some()).to_string(),
    );
    g(
        "openjbod_last_poll_timestamp_seconds",
        "Unix time of the last poll attempt.",
        now.to_string(),
    );
    if let Some(s) = status {
        g(
            "openjbod_uptime_seconds",
            "Board uptime.",
            (s.uptime / 1000).to_string(),
        );
        g("openjbod_fan_rpm", "Fan speed.", s.fan.rpm.to_string());
        g(
            "openjbod_fan_percent",
            "Fan duty.",
            s.fan.speed_percent.to_string(),
        );
        g(
            "openjbod_powered",
            "1 when the shelf is powered on.",
            u8::from(s.power.state == "on").to_string(),
        );
    }
    o
}

/// File name for an instance inside the textfile directory.
pub fn file_name(tank: &str) -> String {
    format!("tankard-{tank}.prom")
}

/// Write `body` atomically into `dir`.
pub fn write(dir: &Path, tank: &str, body: &str) -> io::Result<()> {
    let name = file_name(tank);
    let tmp = dir.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, dir.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn down_board_has_up_zero_and_label() {
        let out = render("shelf-a", 100, None);
        assert!(out.contains("openjbod_up{tank=\"shelf-a\"} 0\n"));
        assert!(out.contains("openjbod_last_poll_timestamp_seconds{tank=\"shelf-a\"} 100\n"));
        assert!(
            out.lines()
                .filter(|l| !l.starts_with('#'))
                .all(|l| l.contains("tank=\"shelf-a\""))
        );
    }

    #[test]
    fn atomic_write_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("tankard-prom-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir, "a", "x\n").unwrap();
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("tankard-a.prom")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
