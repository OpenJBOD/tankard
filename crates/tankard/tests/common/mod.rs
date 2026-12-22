//! Shared rig: one board mock plus the files one tankard instance needs.
//! Everything lives under a per-rig temp dir, so rigs never share state.
#![allow(dead_code)]

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tank_mock::{Mock, Options};

static N: AtomicU32 = AtomicU32::new(0);

pub struct Rig {
    pub name: String,
    pub token: String,
    pub dir: PathBuf,
    pub mock: Mock,
    pub cfg: PathBuf,
    pub cred: PathBuf,
    pub prom: PathBuf,
    pub byid: PathBuf,
    pub notify: PathBuf,
}

pub const BIN: &str = env!("CARGO_BIN_EXE_tankard");

impl Rig {
    pub fn new(name: &str, token: &str) -> Rig {
        Rig::with(
            name,
            token,
            Options::default(),
            "[\"/bin/sh\", \"-c\", \"exit 0\"]",
        )
    }

    /// Required keys only, plus `tls.insecure_http` because the mock speaks
    /// plain HTTP. No drives exist, so the default smartctl path is never run.
    pub fn minimal(name: &str, token: &str) -> Rig {
        let r = Rig::new(name, token);
        std::fs::write(
            &r.cfg,
            format!(
                "[tank]\nurl = \"{}\"\n[tls]\ninsecure_http = true\n[metrics]\ndir = \"{}\"\n\
                 [smart]\ndevices = [\"{}/ata-*\"]\n\
                 [fan]\ncurve = [[30.0, 20.0], [40.0, 40.0], [50.0, 100.0]]\n\
                 min_percent = 20\nhysteresis_c = 2.0\nmax_drop_percent = 5\n",
                r.mock.url(),
                r.prom.display(),
                r.byid.display()
            ),
        )
        .unwrap();
        r
    }

    /// `guard` is the TOML text of `power.off_guard`, or empty for a missing key.
    pub fn with(name: &str, token: &str, opts: Options, guard: &str) -> Rig {
        let dir = std::env::temp_dir().join(format!(
            "tankard-it-{}-{}-{name}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["cred", "prom", "by-id"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::write(dir.join("cred/token"), format!("{token}\n")).unwrap();
        let mock = Mock::start_with(token, opts).unwrap();
        let guard_line = if guard.is_empty() {
            String::new()
        } else {
            format!("off_guard = {guard}\n")
        };
        let smartctl = dir.join("smartctl");
        std::fs::write(
            &smartctl,
            "#!/bin/sh\nd=\"$(dirname \"$0\")\"\nfor a; do last=\"$a\"; done\necho \"$@\" >> \"$d/calls.log\"\n\
             [ -f \"$d/slow\" ] && sleep \"$(cat \"$d/slow\")\"\n\
             f=\"$d/fixture-$(basename \"$last\").json\"\n[ -f \"$f\" ] || exit 1\ncat \"$f\"\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&smartctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cfg = dir.join(format!("{name}.toml"));
        std::fs::write(
            &cfg,
            format!(
                "[tank]\nurl = \"{url}\"\n[tls]\ninsecure_http = true\n[metrics]\ndir = \"{prom}\"\n\
                 [power]\n{guard_line}guard_timeout_secs = 2\n\
                 [smart]\nsmartctl = \"{sc}\"\ndevices = [\"{byid}/ata-*\"]\ntimeout_secs = 5\n\
                 [fan]\ncurve = [[30.0, 20.0], [40.0, 40.0], [50.0, 100.0]]\n\
                 min_percent = 20\nhysteresis_c = 2.0\nmax_drop_percent = 5\n",
                url = mock.url(),
                prom = dir.join("prom").display(),
                sc = smartctl.display(),
                byid = dir.join("by-id").display(),
            ),
        )
        .unwrap();
        Rig {
            name: name.into(),
            token: token.into(),
            cred: dir.join("cred"),
            prom: dir.join("prom"),
            byid: dir.join("by-id"),
            notify: dir.join("notify.sock"),
            cfg,
            dir,
            mock,
        }
    }

    /// A fake drive with a smartctl JSON fixture. `json` None means smartctl fails.
    pub fn drive(&self, id: &str, json: Option<&str>) {
        std::fs::write(self.byid.join(id), "").unwrap();
        if let Some(j) = json {
            std::fs::write(self.dir.join(format!("fixture-{id}.json")), j).unwrap();
        }
    }

    /// Make every later smartctl call take this long.
    pub fn slow_smartctl(&self, secs: u32) {
        std::fs::write(self.dir.join("slow"), secs.to_string()).unwrap();
    }

    pub fn temp_json(c: u32) -> String {
        format!(r#"{{"smartctl":{{"exit_status":0}},"temperature":{{"current":{c}}}}}"#)
    }

    pub const STANDBY: &'static str = r#"{"smartctl":{"exit_status":2,"messages":[{"string":"Device is in STANDBY mode, exit(2)"}]}}"#;

    pub fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(["-c", self.cfg.to_str().unwrap()])
            .args(args)
            .env("CREDENTIALS_DIRECTORY", &self.cred)
            .env_remove("NOTIFY_SOCKET")
            .stdin(Stdio::null());
        c
    }

    pub fn run(&self, args: &[&str]) -> (i32, String, String) {
        let o = self.command(args).output().unwrap();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    }

    pub fn spawn_daemon(&self) -> Child {
        self.command(&["run"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    pub fn prom_file(&self) -> PathBuf {
        self.prom.join(format!("tankard-{}.prom", self.name))
    }

    pub fn wait_prom(&self, secs: u64, ok: impl Fn(&str) -> bool) -> String {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Ok(t) = std::fs::read_to_string(self.prom_file())
                && ok(&t)
            {
                return t;
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for {}",
                self.prom_file().display()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn series(text: &str, name: &str) -> Option<String> {
    text.lines()
        .find(|l| l.starts_with(&format!("{name}{{")))
        .and_then(|l| l.rsplit_once(' '))
        .map(|(_, v)| v.to_owned())
}

pub fn kill(mut c: Child) {
    let _ = c.kill();
    let _ = c.wait();
}
