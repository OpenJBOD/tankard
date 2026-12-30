//! The board's own fan settings: what can be declared in `[tank.environment]`,
//! how the board differs, when a write is refused, and the speed the board's
//! curve gives. Pure functions, no I/O.

use crate::client::{Calibration, Temp, one_line};
use crate::fan::Curve;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value, json};

/// The settings tankard may write besides `fan release`. Names are the
/// firmware's own; an absent key is neither compared nor written.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BoardFan {
    /// `[celsius, percent]`, always five points.
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "api_curve")]
    pub fan_curve: Option<Vec<[f64; 2]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fan_hysteresis_percent: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fan_update_interval_ms: Option<u32>,
    /// 0 onboard probe, 1 header probe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_temp_source: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fan_external_timeout_s: Option<u32>,
}

/// The curve as the API takes it. `check` has made the percents whole.
fn api_curve<S: Serializer>(curve: &Option<Vec<[f64; 2]>>, s: S) -> Result<S::Ok, S::Error> {
    s.collect_seq(
        curve
            .iter()
            .flatten()
            .map(|[t, p]| json!({"temperature": t, "fan_percent": *p as u8})),
    )
}

/// True when `v` has no more than one decimal.
fn one_decimal(v: f64) -> bool {
    (v * 10.0).round() / 10.0 == v
}

/// Every key of `BoardFan`.
const KEYS: [&str; 5] = [
    "fan_curve",
    "fan_hysteresis_percent",
    "fan_update_interval_ms",
    "primary_temp_source",
    "fan_external_timeout_s",
];

impl BoardFan {
    /// The firmware checks almost none of this for a settings POST.
    pub fn check(&self) -> Result<(), String> {
        if let Some(points) = &self.fan_curve {
            if points.len() != 5 {
                return Err(format!(
                    "fan_curve needs exactly 5 points, not {}",
                    points.len()
                ));
            }
            Curve::new(points.iter().map(|p| (p[0], p[1])).collect())?;
            for [t, p] in points {
                if !(0.0..=100.0).contains(t) || !one_decimal(*t) {
                    return Err(format!(
                        "fan_curve temperature {t} must be 0 to 100 with at most one decimal"
                    ));
                }
                if !(1.0..=100.0).contains(p) || p.fract() != 0.0 {
                    return Err(format!(
                        "fan_curve percent {p} must be a whole number from 1 to 100"
                    ));
                }
            }
            if points[4][1] != 100.0 {
                return Err("fan_curve must end at 100 percent".into());
            }
        }
        for (key, value, min, max) in [
            ("fan_hysteresis_percent", self.fan_hysteresis_percent, 0, 50),
            (
                "fan_update_interval_ms",
                self.fan_update_interval_ms,
                1000,
                60_000,
            ),
            ("primary_temp_source", self.primary_temp_source, 0, 1),
            (
                "fan_external_timeout_s",
                self.fan_external_timeout_s,
                30,
                300,
            ),
        ] {
            if value.is_some_and(|v| !(min..=max).contains(&v)) {
                return Err(format!("{key} must be {min} to {max}"));
            }
        }
        Ok(())
    }

    /// The declared keys with their values as the API writes them.
    pub fn declared(&self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(m)) => m,
            _ => unreachable!("a struct of numbers serializes to an object"),
        }
    }

    /// Only the keys in `diffs`.
    pub fn only(&self, diffs: &[Diff]) -> BoardFan {
        let has = |key: &str| diffs.iter().any(|d| d.key == key);
        BoardFan {
            fan_curve: self.fan_curve.clone().filter(|_| has("fan_curve")),
            fan_hysteresis_percent: self
                .fan_hysteresis_percent
                .filter(|_| has("fan_hysteresis_percent")),
            fan_update_interval_ms: self
                .fan_update_interval_ms
                .filter(|_| has("fan_update_interval_ms")),
            primary_temp_source: self
                .primary_temp_source
                .filter(|_| has("primary_temp_source")),
            fan_external_timeout_s: self
                .fan_external_timeout_s
                .filter(|_| has("fan_external_timeout_s")),
        }
    }

    /// Declared keys whose value on the board differs or is missing.
    pub fn diff(&self, board: &Map<String, Value>) -> Vec<Diff> {
        self.declared()
            .into_iter()
            .filter(|(key, want)| !board.get(key).is_some_and(|have| same(have, want)))
            .map(|(key, want)| Diff {
                have: board.get(&key).cloned(),
                key,
                want,
            })
            .collect()
    }

    /// The board's block as it would be after the write.
    pub fn over(&self, board: &Map<String, Value>) -> Map<String, Value> {
        let mut after = board.clone();
        after.extend(self.declared());
        after
    }

    /// The board's present values of the declared keys, or of every key when
    /// none is declared, as config text. A value the config would reject, such
    /// as a timeout of 0, is a comment.
    pub fn board_table(&self, board: &Map<String, Value>) -> String {
        let declared = self.declared();
        let mut s = "[tank.environment]\n".to_owned();
        for key in KEYS {
            if !declared.is_empty() && !declared.contains_key(key) {
                continue;
            }
            if let Some(v) = board.get(key) {
                let line = format!("{key} = {}", as_toml(v));
                let fits = toml::from_str::<BoardFan>(&line).is_ok_and(|f| f.check().is_ok());
                s.push_str(&if fits {
                    format!("{line}\n")
                } else {
                    format!("# {line}   # the config does not take this value\n")
                });
            }
        }
        s
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Diff {
    pub key: String,
    /// `None`: this firmware does not have the key.
    pub have: Option<Value>,
    pub want: Value,
}

impl std::fmt::Display for Diff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (key, want) = (&self.key, as_toml(&self.want));
        match &self.have {
            Some(have) => write!(f, "{key}: {} -> {want}", as_toml(have)),
            None => write!(f, "{key}: not supported by this firmware (config: {want})"),
        }
    }
}

/// Equal as JSON, with 25 and 25.0 the same number.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, a)| b.get(k).is_some_and(|b| same(a, b)))
        }
        _ => a == b,
    }
}

/// A board value as this config writes it: curve points become pairs.
fn as_toml(v: &Value) -> String {
    match points(v) {
        Some(p) => {
            let p: Vec<_> = p.iter().map(|(t, p)| format!("[{t:?}, {p:?}]")).collect();
            format!("[{}]", p.join(", "))
        }
        None => one_line(&v.to_string()),
    }
}

fn points(v: &Value) -> Option<Vec<(f64, f64)>> {
    v.as_array()?
        .iter()
        .map(|p| Some((p["temperature"].as_f64()?, p["fan_percent"].as_f64()?)))
        .collect()
}

fn number(env: &Map<String, Value>, key: &str) -> Result<u64, String> {
    env.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{key} is missing on the board, or not a whole number"))
}

/// Keys on the board that changed between two reads and are not declared.
pub fn changed_elsewhere(
    declared: &BoardFan,
    before: &Map<String, Value>,
    after: &Map<String, Value>,
) -> Vec<String> {
    let declared = declared.declared();
    let mut keys: Vec<_> = before.keys().chain(after.keys()).collect();
    keys.sort();
    keys.dedup();
    let show = |v: Option<&Value>| v.map_or("absent".to_owned(), as_toml);
    keys.into_iter()
        .filter(|k| !declared.contains_key(*k) && before.get(*k) != after.get(*k))
        .map(|k| {
            format!(
                "{}: {} -> {}",
                one_line(k),
                show(before.get(k)),
                show(after.get(k))
            )
        })
        .collect()
}

/// The reading of the probe `primary_temp_source` names, without the firmware's
/// silent fallback to another sensor.
fn chosen_probe(env: &Map<String, Value>, temp: &Temp) -> Result<f64, String> {
    let (name, sensor) = match number(env, "primary_temp_source")? {
        0 => ("onboard", Some(&temp.ds18b20)),
        1 => ("header", temp.ds18b20_ext.as_ref()),
        n => return Err(format!("primary_temp_source is {n}, not 0 or 1")),
    };
    sensor
        .filter(|s| s.valid)
        .map(|s| s.temperature)
        .ok_or_else(|| {
            format!(
                "the {name} probe (primary_temp_source) gives no valid reading, so the \
                 board would use another sensor on the same curve"
            )
        })
}

/// Why the board must not run, or be given, the settings block `env`. Undeclared
/// keys count too. `cal` is `None` when the firmware has no calibration.
pub fn refusals(env: &Map<String, Value>, cal: Option<&Calibration>, temp: &Temp) -> Vec<String> {
    let mut why = Vec::new();
    match cal.map(|c| c.state.as_str()) {
        Some("idle" | "done" | "aborted" | "error") => {}
        Some(s) => why.push(format!(
            "fan calibration state is {s:?}, and a sweep must not be disturbed"
        )),
        None => why.push("this firmware has no fan calibration".into()),
    }
    match env.get("use_external_fan_control") {
        Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => why.push(
            "use_external_fan_control is on, so the board's curve does not run; stop what \
             drives the fan, then `fan release`"
                .into(),
        ),
        _ => why.push("use_external_fan_control is missing on the board".into()),
    }
    let min_spin = number(env, "fan_cal_min_spin_percent");
    if let Ok(n) = min_spin
        && !(1..=100).contains(&n)
    {
        why.push(format!(
            "fan_cal_min_spin_percent is {n}: no stored calibration, so the board may run \
             the fan to 100% by itself at any moment; keep clear of it"
        ));
    }
    // The first percent, unless the board holds a curve that falls.
    let low = env
        .get("fan_curve")
        .and_then(points)
        .filter(|c| c.len() == 5)
        .map(|c| c.iter().map(|p| p.1).fold(f64::INFINITY, f64::min));
    match low {
        None => why.push("fan_curve on the board is not five points; declare fan_curve".into()),
        Some(low) if low <= 0.0 => why.push(
            "fan_curve starts at 0%, which stops the fans whatever fan_min_drive_percent \
             says; declare fan_curve"
                .into(),
        ),
        Some(_) => {}
    }
    let mut above =
        |key: &str, limit: Result<u64, String>, or_equal: bool, effect: &str| match (low, limit) {
            (_, Err(e)) => why.push(e),
            (Some(low), Ok(n)) if low < n as f64 || (low == n as f64 && !or_equal) => {
                let than = if or_equal { "below" } else { "not above" };
                why.push(format!(
                    "fan_curve starts at {low}%, {than} {key} {n}: {effect}"
                ));
            }
            _ => {}
        };
    above(
        "fan_cal_min_spin_percent",
        min_spin,
        true,
        "the fan may not start",
    );
    above(
        "fan_min_drive_percent",
        number(env, "fan_min_drive_percent"),
        true,
        "the board would raise it without saying so",
    );
    above(
        "fan_hysteresis_percent",
        number(env, "fan_hysteresis_percent"),
        false,
        "a stopped fan could stay stopped; declare fan_curve or fan_hysteresis_percent",
    );
    if let Err(e) = chosen_probe(env, temp) {
        why.push(e);
    }
    why
}

/// The percent the board's fan loop sets for `env` now: its interpolation in
/// `float`, rounded half up, then its minimum drive. Hysteresis is left out,
/// because the state it depends on is not readable.
pub fn expected_percent(env: &Map<String, Value>, temp: &Temp) -> Option<u8> {
    let t = chosen_probe(env, temp).ok()? as f32;
    let curve = points(env.get("fan_curve")?).filter(|c| c.len() == 5)?;
    let c: Vec<(f32, f32)> = curve.iter().map(|p| (p.0 as f32, p.1 as f32)).collect();
    let percent = c
        .windows(2)
        .find(|w| t <= w[1].0)
        .map_or(c[4].1, |w| {
            let ((t0, p0), (t1, p1)) = (w[0], w[1]);
            if t <= t0 {
                p0
            } else if t >= t1 {
                p1
            } else {
                p0 + (t - t0) / (t1 - t0) * (p1 - p0)
            }
        })
        .clamp(0.0, 100.0);
    let percent = (percent + 0.5) as u8;
    let min = number(env, "fan_min_drive_percent").unwrap_or(0).min(100) as u8;
    Some(if percent > 0 { percent.max(min) } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fan(text: &str) -> Result<BoardFan, String> {
        let f: BoardFan = toml::from_str(text).map_err(|e| e.to_string())?;
        f.check().map(|()| f)
    }

    fn curve(points: &str) -> Result<BoardFan, String> {
        fan(&format!("fan_curve = {points}"))
    }

    #[test]
    fn a_curve_the_board_cannot_hold_is_an_error() {
        let ok = "[[0, 1], [35.5, 40], [40.0, 40.0], [45.0, 75.0], [100, 100]]";
        curve(ok).unwrap();
        for (points, says) in [
            ("[[30, 30], [40, 40], [50, 50], [60, 100]]", "exactly 5"),
            (
                "[[10, 30], [20, 30], [30, 30], [40, 40], [50, 50], [60, 100]]",
                "exactly 5",
            ),
            (
                "[[30, 30], [40, 40], [40, 50], [50, 60], [60, 100]]",
                "must increase",
            ),
            (
                "[[30, 30], [40, 40], [35, 50], [50, 60], [60, 100]]",
                "must increase",
            ),
            (
                "[[30, 30], [40, 40], [45, 39], [50, 60], [60, 100]]",
                "monotonic",
            ),
            (
                "[[-1, 30], [40, 40], [45, 50], [50, 60], [60, 100]]",
                "temperature",
            ),
            (
                "[[30, 30], [40, 40], [45, 50], [50, 60], [100.1, 100]]",
                "temperature",
            ),
            (
                "[[30.25, 30], [40, 40], [45, 50], [50, 60], [60, 100]]",
                "one decimal",
            ),
            (
                "[[30, 0], [40, 40], [45, 50], [50, 60], [60, 100]]",
                "whole number from 1",
            ),
            (
                "[[30, 30.5], [40, 40], [45, 50], [50, 60], [60, 100]]",
                "whole number",
            ),
            (
                "[[30, 30], [40, 40], [45, 50], [50, 60], [60, 101]]",
                "out of range",
            ),
            (
                "[[30, 30], [40, 40], [45, 50], [50, 60], [60, 99]]",
                "end at 100",
            ),
        ] {
            let e = curve(points).unwrap_err();
            assert!(e.contains(says), "{points}: {e}");
        }
        assert!(curve("[[nan, 30], [40, 40], [45, 50], [50, 60], [60, 100]]").is_err());
        assert!(curve("[[30, nan], [40, 40], [45, 50], [50, 60], [60, 100]]").is_err());
    }

    #[test]
    fn numbers_have_the_ranges_the_board_does_not_check() {
        for (key, good, bad) in [
            ("fan_hysteresis_percent", ["0", "50"], ["-1", "51"]),
            (
                "fan_update_interval_ms",
                ["1000", "60000"],
                ["999", "60001"],
            ),
            ("primary_temp_source", ["0", "1"], ["2", "true"]),
            ("fan_external_timeout_s", ["30", "300"], ["29", "301"]),
        ] {
            for v in good {
                fan(&format!("{key} = {v}")).unwrap();
            }
            for v in bad {
                let e = fan(&format!("{key} = {v}")).unwrap_err();
                assert!(e.contains(key), "{key} = {v}: {e}");
            }
        }
    }

    #[test]
    fn keys_that_are_never_written_are_unknown() {
        for key in [
            "fan_pwm_base_hz",
            "fan_pwm_divide",
            "fan_tach_pulses_per_rev",
            "fan_tach_edges",
            "fan_tach_range",
            "fan_min_drive_percent",
            "fan_cal_min_spin_percent",
            "fan_cal_max_rpm",
            "use_external_fan_control",
            "fan_curv",
        ] {
            let e = fan(&format!("{key} = 1")).unwrap_err();
            assert!(e.contains("unknown field"), "{key}: {e}");
        }
    }

    fn temp(onboard: Option<f64>, header: Option<f64>) -> Temp {
        let probe = |t: Option<f64>| json!({"temperature": t.unwrap_or(0.0), "valid": t.is_some()});
        serde_json::from_value(json!({
            "active_source": "x", "active_temperature": 0.0,
            "ds18b20": probe(onboard), "ds18b20_ext": probe(header)
        }))
        .unwrap()
    }

    fn env(curve: [(f64, u8); 5], source: u8, min_drive: u8) -> Map<String, Value> {
        let points: Vec<_> = curve
            .iter()
            .map(|(t, p)| json!({"temperature": t, "fan_percent": p}))
            .collect();
        let v = json!({"fan_curve": points, "primary_temp_source": source,
            "fan_min_drive_percent": min_drive});
        v.as_object().unwrap().clone()
    }

    /// Values from the firmware's own `calculate_fan_speed`, compiled for a host.
    #[test]
    fn the_expected_speed_is_the_firmwares() {
        let c = [(25.0, 30), (35.0, 40), (40.0, 55), (45.0, 75), (50.0, 100)];
        for (t, percent) in FIRMWARE {
            let got = expected_percent(&env(c, 0, 0), &temp(Some(t), None));
            assert_eq!(got, Some(percent), "{t}");
        }
        // The chosen probe counts, and the minimum drive lifts all but 0%.
        let (e, t) = (env(c, 1, 45), temp(Some(50.0), Some(25.0)));
        assert_eq!(expected_percent(&e, &t), Some(45));
        assert_eq!(expected_percent(&env(c, 0, 45), &t), Some(100));
        let off = [(25.0, 0), (35.0, 40), (40.0, 55), (45.0, 75), (50.0, 100)];
        assert_eq!(expected_percent(&env(off, 1, 45), &t), Some(0));
        assert_eq!(
            expected_percent(&env(c, 1, 0), &temp(Some(30.0), None)),
            None
        );
    }

    const FIRMWARE: [(f64, u8); 9] = [
        (0.0, 30),
        (25.0, 30),
        (29.44, 34),
        (29.5, 35),
        (31.5, 37),
        (37.17, 47),
        (40.0, 55),
        (48.3, 92),
        (61.0, 100),
    ];
}
