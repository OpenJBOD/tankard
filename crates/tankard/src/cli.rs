//! Command line. Exit codes: 0 ok, 1 error, 2 usage, 3 power-off refused, 4 wait timed out.

use crate::{client::Client, config, daemon, guard};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

#[derive(Debug, Parser)]
#[command(
    name = "tankard",
    version,
    about = "Host-side companion for OpenJBOD Tank boards"
)]
pub struct Cli {
    /// Board instance name; reads /etc/tankard/<NAME>.toml.
    #[arg(long, short = 't', global = true)]
    pub tank: Option<String>,
    /// Config file path. The instance name is then --tank, else the file stem.
    #[arg(long, short = 'c', global = true)]
    pub config: Option<PathBuf>,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Run the daemon (poll, metrics, fan loop).
    Run,
    /// Print board status.
    Status,
    /// Print temperatures.
    Temp,
    /// Print fan state, or release external fan control.
    Fan {
        #[command(subcommand)]
        action: Option<FanAction>,
    },
    /// Show or change shelf power. Off runs the configured guard first.
    Power { state: Option<PowerState> },
    /// Show or set the locator beacon.
    Led { state: Option<OnOff> },
    /// Validate the config and warn about what is missing on this host. --dropin prints the systemd drop-in for this instance.
    CheckConfig {
        #[arg(long)]
        dropin: bool,
    },
    /// Wait until the shelf is powered.
    Wait {
        /// Seconds to wait before giving up.
        #[arg(long)]
        timeout: u64,
    },
}

#[derive(Debug, Subcommand)]
pub enum FanAction {
    /// Hand fan control back to the board's own curve. Idempotent.
    Release,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PowerState {
    On,
    Off,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum OnOff {
    On,
    Off,
}

impl Cli {
    pub fn instance(&self) -> Result<(String, PathBuf), String> {
        let name = match (&self.tank, &self.config) {
            (Some(n), _) => n.clone(),
            (None, Some(p)) => p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_owned(),
            (None, None) => return Err("give --tank <name> or -c <path>".into()),
        };
        if !config::valid_name(&name) {
            return Err(format!(
                "instance name {name:?} must match [a-z0-9][a-z0-9_-]*"
            ));
        }
        let path = self
            .config
            .clone()
            .unwrap_or_else(|| config::default_path(&name));
        Ok((name, path))
    }
}

fn token() -> Result<String, String> {
    let dir = std::env::var("CREDENTIALS_DIRECTORY")
        .map_err(|_| "CREDENTIALS_DIRECTORY unset (run under systemd, or export it)".to_owned())?;
    std::fs::read_to_string(std::path::Path::new(&dir).join("token"))
        .map_err(|e| format!("credential token: {e}"))
}

pub fn run(cli: Cli) -> ExitCode {
    match dispatch(&cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("<3>tankard: {e}");
            ExitCode::from(1)
        }
    }
}

fn client(cfg: &config::Config) -> Result<Client, String> {
    Client::new(&cfg.tank.url, &token()?, &cfg.tls).map_err(|e| e.to_string())
}

fn dispatch(cli: &Cli) -> Result<ExitCode, String> {
    let (name, path) = cli.instance()?;
    let off = matches!(
        cli.cmd,
        Cmd::Power {
            state: Some(PowerState::Off)
        }
    );
    let cfg = match config::Config::load(&path) {
        Ok(c) => c,
        // Power-off fails closed: a config that cannot be read, or that lacks
        // the guard, refuses the off rather than erroring generically.
        Err(e) if off => {
            eprintln!("<3>tankard: power off refused: {e}");
            return Ok(ExitCode::from(3));
        }
        Err(e) => return Err(e.to_string()),
    };
    match &cli.cmd {
        Cmd::CheckConfig { dropin } => {
            if *dropin {
                print!("{}", cfg.dropin());
            } else {
                for w in cfg.warnings() {
                    eprintln!("<4>tankard: tank {name}: {w}");
                }
                println!("tank {name}: config ok ({})", path.display());
            }
        }
        Cmd::Run => {
            // SIGTERM's default action is safe: shadow mode holds no board state,
            // and drive mode requires a board that times a silent host out.
            daemon::run(&name, &cfg, &token()?, daemon::Intervals::default())?;
        }
        Cmd::Status => {
            let s = client(&cfg)?.status().map_err(|e| e.to_string())?;
            let fan = if s.fan.valid {
                format!("{}% {} rpm", s.fan.speed_percent, s.fan.rpm)
            } else {
                "unreadable".into()
            };
            println!(
                "tank {name}: power {} fan {fan} uptime {}s",
                s.power.state,
                s.uptime / 1000
            );
        }
        Cmd::Temp => {
            let t = client(&cfg)?.temp().map_err(|e| e.to_string())?;
            println!(
                "tank {name}: {:.1} C ({}) onboard {:.1} C valid {}",
                t.active_temperature, t.active_source, t.ds18b20.temperature, t.ds18b20.valid
            );
        }
        Cmd::Fan { action: None } => {
            let f = client(&cfg)?.fan().map_err(|e| e.to_string())?;
            let control = f.control.map_or(String::new(), |c| {
                format!(" mode {} board target {}%", c.mode, c.target_percent)
            });
            println!(
                "tank {name}: fan {}% {} rpm{control} fault {}",
                f.pwm.percent, f.fan.rpm, f.fan.fault
            );
        }
        Cmd::Fan {
            action: Some(FanAction::Release),
        } => {
            let changed = client(&cfg)?.fan_release().map_err(|e| e.to_string())?;
            println!(
                "tank {name}: fan control {}",
                if changed {
                    "released"
                } else {
                    "already released"
                }
            );
        }
        Cmd::Led { state: None } => {
            let s = client(&cfg)?.status().map_err(|e| e.to_string())?;
            println!(
                "tank {name}: beacon {}",
                if s.beacon { "on" } else { "off" }
            );
        }
        Cmd::Led { state: Some(st) } => {
            let on = matches!(st, OnOff::On);
            client(&cfg)?.set_beacon(on).map_err(|e| e.to_string())?;
            println!("tank {name}: beacon {}", if on { "on" } else { "off" });
        }
        Cmd::Power { state: None } => {
            let p = client(&cfg)?.power().map_err(|e| e.to_string())?;
            println!(
                "tank {name}: power {}",
                if p.powered_on { "on" } else { "off" }
            );
        }
        Cmd::Power {
            state: Some(PowerState::On),
        } => {
            client(&cfg)?.set_power(true).map_err(|e| e.to_string())?;
            println!("tank {name}: power on");
        }
        Cmd::Power {
            state: Some(PowerState::Off),
        } => {
            // The guard runs first and decides; the board is not contacted
            // (and the token not even read) unless it exits 0 in time.
            let timeout = Duration::from_secs(cfg.power.guard_timeout_secs);
            if let Err(r) = guard::check(cfg.power.off_guard.as_deref(), timeout) {
                eprintln!("<3>tankard: {r}");
                return Ok(ExitCode::from(3));
            }
            client(&cfg)?.set_power(false).map_err(|e| e.to_string())?;
            println!("tank {name}: power off");
        }
        Cmd::Wait { timeout } => {
            let c = client(&cfg)?;
            let deadline = Instant::now() + Duration::from_secs(*timeout);
            loop {
                match c.power() {
                    Ok(p) if p.powered_on => {
                        println!("tank {name}: powered");
                        break;
                    }
                    Ok(_) => {}
                    // Waiting does not fix a token.
                    Err(e) if e.status == Some(401) => return Err(e.to_string()),
                    Err(e) => eprintln!("<4>tankard: tank {name}: power read failed: {e}"),
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    eprintln!("<3>tankard: tank {name}: not powered after {timeout}s");
                    return Ok(ExitCode::from(4));
                }
                std::thread::sleep(left.min(Duration::from_secs(2)));
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_from_tank_or_file_stem() {
        let c = Cli::parse_from(["tankard", "--tank", "a", "status"]);
        assert_eq!(
            c.instance().unwrap(),
            ("a".into(), PathBuf::from("/etc/tankard/a.toml"))
        );
        let c = Cli::parse_from(["tankard", "-c", "/x/b.toml", "status"]);
        assert_eq!(c.instance().unwrap().0, "b");
        assert!(Cli::parse_from(["tankard", "status"]).instance().is_err());
    }
}
