//! Command line. Exit codes: 0 ok, 1 error, 2 usage, 3 refused with nothing
//! sent (`power off`, `fan apply`), 4 wait timed out, 5 `fan diff` found a difference.

use crate::board_fan::{self, BoardFan};
use crate::client::{Calibration, Client, EnvironmentPatch};
use crate::{client, config, daemon, guard};
use clap::{Parser, Subcommand};
use serde_json::{Map, Value};
use std::io::{BufRead, IsTerminal, Write};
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
    /// Print fan state, compare or apply the board's own fan settings, or release external fan control.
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
    /// Show how the board differs from [tank.environment]. With nothing declared, show the board's settings as config text. Never writes. Exit 5 when it differs.
    Diff,
    /// Write what differs from [tank.environment] to the board, after asking, and read it back. The speed changes at once.
    Apply {
        /// Do not ask. Every refusal still holds.
        #[arg(long)]
        yes: bool,
    },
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

/// `None` when the firmware has no calibration, which it says with a 404.
fn calibration(c: &Client) -> Result<Option<Calibration>, client::Error> {
    match c.calibration() {
        Err(e) if e.status == Some(404) => Ok(None),
        r => r.map(Some),
    }
}

fn fan_diff(name: &str, c: &Client, want: &BoardFan) -> Result<u8, String> {
    let e = |e: client::Error| e.to_string();
    let temp = c.temp().map_err(e)?;
    let cal = calibration(c).map_err(e)?;
    let board = c.environment().map_err(e)?;
    let diffs = want.diff(&board);
    for d in &diffs {
        println!("tank {name}: {d}");
    }
    let undeclared = want.declared().is_empty();
    if undeclared {
        println!("tank {name}: nothing declared in [tank.environment]; the board now has:");
        print!("{}", want.board_table(&board));
    } else if diffs.is_empty() {
        println!("tank {name}: the board matches [tank.environment]");
    }
    let info = [
        "fan_pwm_base_hz",
        "fan_min_drive_percent",
        "fan_cal_min_spin_percent",
        "fan_cal_max_rpm",
    ]
    .map(|k| {
        format!(
            "{k} {}",
            board
                .get(k)
                .map_or("absent".into(), |v| client::one_line(&v.to_string()))
        )
    });
    let state = cal.as_ref().map_or("absent", |c| c.state.as_str());
    println!(
        "tank {name}: not managed: {}, calibration {state}",
        info.join(", ")
    );
    if undeclared {
        return Ok(0);
    }
    for why in board_fan::refusals(&want.over(&board), cal.as_ref(), &temp) {
        eprintln!("<4>tankard: tank {name}: `fan apply` would refuse: {why}");
    }
    Ok(if diffs.is_empty() { 0 } else { 5 })
}

/// Who agrees to a `fan apply` write.
pub enum Consent<'a> {
    /// `--yes`.
    Given,
    /// Ask, and read the answer here.
    Ask(&'a mut dyn BufRead),
    /// Nobody to ask.
    NoTerminal,
}

/// One reading of the board and what it means for the write.
struct FanPlan {
    before: Map<String, Value>,
    temp: client::Temp,
    diffs: Vec<board_fan::Diff>,
    refused: Vec<String>,
    /// What the operator agrees to; empty when there is nothing to send.
    shown: String,
}

fn fan_plan(name: &str, c: &Client, want: &BoardFan) -> Result<FanPlan, String> {
    let e = |e: client::Error| e.to_string();
    let fan = c.fan().map_err(e)?;
    let temp = c.temp().map_err(e)?;
    // Before the settings: a sweep saves its result before it reports done.
    let cal = calibration(c).map_err(e)?;
    let before = c.environment().map_err(e)?;

    let diffs = want.diff(&before);
    let after = want.over(&before);
    let mut refused = board_fan::refusals(&after, cal.as_ref(), &temp);
    refused.extend(
        diffs
            .iter()
            .filter(|d| d.have.is_none())
            .map(|d| d.to_string()),
    );
    let mut shown = String::new();
    if !diffs.is_empty() {
        for d in &diffs {
            shown += &format!("tank {name}: {d}\n");
        }
        let speed = match board_fan::expected_percent(&after, &temp) {
            Some(expected) => outlook(fan.pwm.percent, expected),
            None if refused.is_empty() => return Err("no expected speed".into()),
            None => String::new(),
        };
        shown += &format!(
            "The board's present values, to go back to:\n{}\ntank {name}: {}",
            want.board_table(&before),
            speed
        );
    }
    Ok(FanPlan {
        before,
        temp,
        diffs,
        refused,
        shown,
    })
}

/// What the fan will do. One percent either way is rounding.
fn outlook(now: u8, expected: u8) -> String {
    if now.abs_diff(expected) <= 1 {
        format!("the fan will stay about the same, {now}% now and about {expected}% after")
    } else if expected > now {
        format!(
            "the fan will speed up from {now}% to about {expected}%, within about a second and with no ramp. Keep clear of the fans."
        )
    } else {
        format!("the fan will slow down from {now}% to about {expected}%, with no ramp")
    }
}

/// True when the write is refused, with the reasons printed.
fn fan_refused(name: &str, plan: &FanPlan) -> bool {
    for why in &plan.refused {
        eprintln!("<3>tankard: tank {name}: fan apply refused, nothing sent: {why}");
    }
    !plan.refused.is_empty()
}

/// Only a typed `yes` agrees; end of input or a failed read does not.
fn agreed(answer: &mut dyn BufRead) -> bool {
    print!("Write this to the board? Only \"yes\" is accepted: ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    answer.read_line(&mut line).is_ok() && line.trim() == "yes"
}

/// Reads everything, decides, asks, writes once, then trusts only what it reads back.
pub fn fan_apply(
    name: &str,
    c: &Client,
    want: &BoardFan,
    consent: Consent<'_>,
) -> Result<u8, String> {
    let mut plan = fan_plan(name, c, want)?;
    if plan.diffs.is_empty() {
        println!("tank {name}: the board matches [tank.environment], nothing sent");
        return Ok(0);
    }
    if fan_refused(name, &plan) {
        return Ok(3);
    }
    println!("{}", plan.shown);

    let not_sent = |why: &str| {
        eprintln!("<3>tankard: tank {name}: nothing sent: {why}");
        Ok(3)
    };
    match consent {
        Consent::Given => {}
        Consent::NoTerminal => {
            return not_sent(
                "stdin is not a terminal to ask on; use --yes to apply without asking",
            );
        }
        Consent::Ask(answer) => {
            if !agreed(answer) {
                return not_sent("the answer was not \"yes\"");
            }
            // The board may have changed while the question was open.
            let shown = plan.shown;
            plan = fan_plan(name, c, want)?;
            if fan_refused(name, &plan) {
                return Ok(3);
            }
            if plan.shown != shown {
                return not_sent("the values shown have changed since; run it again");
            }
        }
    }
    let FanPlan {
        before,
        temp,
        diffs,
        ..
    } = plan;

    let posted = c.patch_environment(&EnvironmentPatch::Fan(want.only(&diffs)));
    if let Err(e) = &posted {
        eprintln!("<4>tankard: tank {name}: {e}; reading the settings back");
    }
    let unread = |e: client::Error| {
        format!("tank {name}: the write was sent but not confirmed, the board may be changed: {e}")
    };
    let now = c.environment().map_err(unread)?;
    let cal = calibration(c).map_err(unread)?;
    for line in board_fan::changed_elsewhere(want, &before, &now) {
        println!("tank {name}: changed meanwhile, not by this command: {line}");
    }
    let mut wrong: Vec<String> = want
        .diff(&now)
        .iter()
        .map(|d| format!("not applied: {d}"))
        .collect();
    wrong.extend(board_fan::refusals(&now, cal.as_ref(), &temp));
    if !wrong.is_empty() {
        for w in wrong {
            eprintln!("<3>tankard: tank {name}: after the write: {w}");
        }
        return Err(format!(
            "tank {name}: the board is not as declared and may be partly changed"
        ));
    }
    println!("tank {name}: applied and read back");

    std::thread::sleep(Duration::from_secs(3));
    match c.fan() {
        Ok(f) => println!(
            "tank {name}: fan {}% {} rpm, calibrated top {} rpm",
            f.pwm.percent,
            f.fan.rpm,
            now.get("fan_cal_max_rpm")
                .map_or("unknown".into(), |v| client::one_line(&v.to_string()))
        ),
        Err(e) => eprintln!("<4>tankard: tank {name}: {e}"),
    }
    Ok(0)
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
        Cmd::Fan {
            action: Some(action @ (FanAction::Diff | FanAction::Apply { .. })),
        } => {
            let want = &cfg.tank.environment;
            if want.declared().is_empty() && matches!(action, FanAction::Apply { .. }) {
                println!("tank {name}: nothing declared in [tank.environment]");
                return Ok(ExitCode::SUCCESS);
            }
            let c = client(&cfg)?;
            return match action {
                FanAction::Apply { yes } => {
                    let mut stdin = std::io::stdin().lock();
                    let consent = if *yes {
                        Consent::Given
                    } else if stdin.is_terminal() {
                        Consent::Ask(&mut stdin)
                    } else {
                        Consent::NoTerminal
                    };
                    fan_apply(&name, &c, want, consent)
                }
                _ => fan_diff(&name, &c, want),
            }
            .map(ExitCode::from);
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
