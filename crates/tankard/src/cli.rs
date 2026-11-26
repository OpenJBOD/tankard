//! Command line. `tankard --tank <name> <cmd>` reads `/etc/tankard/<name>.toml`;
//! `-c <path>` names a config file directly.
//!
//! Exit codes: 0 ok, 1 error, 2 usage, 3 power-off refused, 70 not yet implemented.

use crate::{client::Client, config};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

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
    /// Run the daemon (poll, metrics, shadow fan loop).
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
    /// Show or toggle the locator beacon.
    Led,
    /// Validate the config. --dropin prints the systemd drop-in for this instance.
    CheckConfig {
        #[arg(long)]
        dropin: bool,
    },
    /// Wait until the shelf is powered.
    Wait {
        #[arg(long)]
        powered: bool,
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

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum PowerState {
    On,
    Off,
}

impl Cli {
    /// Resolve the instance name and config path.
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

/// Read the API token from the systemd credential `token`.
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

fn dispatch(cli: &Cli) -> Result<ExitCode, String> {
    let (name, path) = cli.instance()?;
    let cfg = config::Config::load(&path).map_err(|e| e.to_string())?;
    match &cli.cmd {
        Cmd::CheckConfig { dropin } => {
            if *dropin {
                print!("{}", cfg.dropin());
            } else {
                println!("tank {name}: config ok ({})", path.display());
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Status => {
            let c = Client::new(
                &cfg.tank.url,
                &token()?,
                cfg.tls.insecure_http,
                cfg.tls.pin_sha256.as_deref(),
            )
            .map_err(|e| e.to_string())?;
            let s = c.status().map_err(|e| e.to_string())?;
            println!(
                "tank {name}: power {} fan {}% {} rpm uptime {}s",
                s.power.state,
                s.fan.speed_percent,
                s.fan.rpm,
                s.uptime / 1000
            );
            Ok(ExitCode::SUCCESS)
        }
        _ => {
            eprintln!("<4>tankard: this command is not implemented yet (v0.1)");
            Ok(ExitCode::from(70))
        }
    }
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
