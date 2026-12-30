//! Fan controller: pure functions, no I/O. Any unknown input gives 100.

#[derive(Debug, Clone, PartialEq)]
pub struct Curve(Vec<(f64, f64)>);

impl Curve {
    /// Points are `(celsius, percent)`. Temperatures must strictly increase,
    /// percents must not decrease and must stay within 0..=100.
    pub fn new(points: Vec<(f64, f64)>) -> Result<Curve, String> {
        if points.len() < 2 {
            return Err("fan curve needs at least two points".into());
        }
        for (i, &(t, p)) in points.iter().enumerate() {
            if !t.is_finite() || !(0.0..=100.0).contains(&p) {
                return Err(format!("fan curve point {i} is out of range"));
            }
            if i > 0 {
                let (pt, pp) = points[i - 1];
                if t <= pt {
                    return Err(format!("fan curve temperatures must increase (point {i})"));
                }
                if p < pp {
                    return Err(format!("fan curve must be monotonic (point {i})"));
                }
            }
        }
        Ok(Curve(points))
    }

    pub fn lowest_temp(&self) -> f64 {
        self.0[0].0
    }

    pub fn at(&self, t: f64) -> f64 {
        interpolate(&self.0, t)
    }
}

/// Linear interpolation over sorted points, clamped at both ends.
/// An empty list or a NaN temperature gives 100 (fail safe, never a panic).
pub fn interpolate(points: &[(f64, f64)], t: f64) -> f64 {
    let (Some(&first), Some(&last)) = (points.first(), points.last()) else {
        return 100.0;
    };
    if t.is_nan() {
        return 100.0;
    }
    if t <= first.0 {
        return first.1;
    }
    if t >= last.0 {
        return last.1;
    }
    for w in points.windows(2) {
        let ((t0, p0), (t1, p1)) = (w[0], w[1]);
        if t <= t1 {
            return p0 + (p1 - p0) * (t - t0) / (t1 - t0);
        }
    }
    last.1
}

#[derive(Debug, Clone, Copy)]
pub struct Params {
    pub min_percent: u8,
    pub hysteresis_c: f64,
    pub max_drop: u8,
}

#[derive(Debug)]
pub struct Controller {
    curve: Curve,
    params: Params,
    last_target: Option<u8>,
    last_input: Option<f64>,
}

impl Controller {
    pub fn new(curve: Curve, params: Params) -> Controller {
        Controller {
            curve,
            params,
            last_target: None,
            last_input: None,
        }
    }

    pub fn curve(&self) -> &Curve {
        &self.curve
    }

    /// The duty the fan really has. The next step's drop is measured from it.
    pub fn running_at(&mut self, percent: u8) {
        self.last_target = Some(percent);
    }

    pub fn step(&mut self, input: Option<f64>, tank_floor: Option<f64>) -> u8 {
        let (Some(input), Some(tank_floor)) = (input.filter(|c| c.is_finite()), tank_floor) else {
            self.last_input = None;
            self.last_target = Some(100);
            return 100;
        };
        let eff = match self.last_input {
            Some(li) if input <= li && li - input < self.params.hysteresis_c => li,
            _ => input,
        };
        self.last_input = Some(eff);
        // A NaN or out-of-range floor resolves to 100 (f64::max would drop NaN).
        let tank_floor = if tank_floor.is_nan() {
            100.0
        } else {
            tank_floor
        };
        let floor = f64::from(self.params.min_percent)
            .max(tank_floor)
            .min(100.0);
        let at = self.curve.at(eff);
        let want = at.max(floor).min(100.0).ceil() as u8;
        let target = match self.last_target {
            Some(prev) if want < prev => want.max(prev.saturating_sub(self.params.max_drop)),
            _ => want,
        };
        self.last_target = Some(target);
        target
    }
}

/// True when the board's uptime went backwards, meaning it rebooted.
pub fn board_rebooted(prev_uptime_ms: Option<u64>, uptime_ms: u64) -> bool {
    matches!(prev_uptime_ms, Some(p) if uptime_ms < p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curve() -> Curve {
        Curve::new(vec![(30.0, 20.0), (40.0, 40.0), (50.0, 100.0)]).unwrap()
    }
    fn params() -> Params {
        Params {
            min_percent: 20,
            hysteresis_c: 2.0,
            max_drop: 5,
        }
    }

    #[test]
    fn validation() {
        assert!(Curve::new(vec![(30.0, 20.0)]).is_err());
        assert!(Curve::new(vec![(30.0, 50.0), (40.0, 40.0)]).is_err());
        assert!(Curve::new(vec![(40.0, 10.0), (30.0, 20.0)]).is_err());
        assert!(Curve::new(vec![(30.0, 10.0), (30.0, 20.0)]).is_err());
        assert!(Curve::new(vec![(30.0, 10.0), (40.0, 101.0)]).is_err());
        assert!(Curve::new(vec![(30.0, f64::NAN), (40.0, 50.0)]).is_err());
    }

    #[test]
    fn edges_and_interpolation() {
        let c = curve();
        assert_eq!(c.at(0.0), 20.0);
        assert_eq!(c.at(35.0), 30.0);
        assert_eq!(c.at(45.0), 70.0);
        assert_eq!(c.at(99.0), 100.0);
    }

    #[test]
    fn unknown_is_hot() {
        let mut c = Controller::new(curve(), params());
        assert_eq!(c.step(None, Some(0.0)), 100);
        assert_eq!(c.step(Some(f64::INFINITY), Some(0.0)), 100);
        assert_eq!(c.step(Some(f64::NEG_INFINITY), Some(0.0)), 100);
        assert_eq!(c.step(Some(30.0), None), 100);
    }

    #[test]
    fn floor_and_clamp() {
        let mut c = Controller::new(curve(), params());
        assert_eq!(c.step(Some(10.0), Some(0.0)), 20);
        let mut c = Controller::new(curve(), params());
        assert_eq!(c.step(Some(10.0), Some(55.0)), 55);
        let mut c = Controller::new(curve(), params());
        assert_eq!(c.step(Some(90.0), Some(0.0)), 100);
    }

    #[test]
    fn bad_floor_inputs_fail_safe() {
        assert_eq!(interpolate(&[], 40.0), 100.0);
        assert_eq!(interpolate(&[(30.0, 20.0), (40.0, 40.0)], f64::NAN), 100.0);
        for f in [f64::NAN, f64::INFINITY, 250.0, 100.1] {
            let mut c = Controller::new(curve(), params());
            assert_eq!(c.step(Some(10.0), Some(f)), 100, "floor {f}");
        }
        let mut c = Controller::new(curve(), params());
        assert_eq!(c.step(Some(10.0), Some(f64::NEG_INFINITY)), 20);
        let mut c = Controller::new(curve(), params());
        assert_eq!(c.step(Some(f64::NAN), Some(0.0)), 100);
    }

    #[test]
    fn deadband_and_rate_limit() {
        let mut c = Controller::new(curve(), params());
        assert_eq!(c.step(Some(45.0), Some(0.0)), 70);
        // 1 C drop is inside the 2 C deadband: unchanged.
        assert_eq!(c.step(Some(44.0), Some(0.0)), 70);
        // A real drop is rate limited to 5 points per step.
        assert_eq!(c.step(Some(30.0), Some(0.0)), 65);
        assert_eq!(c.step(Some(30.0), Some(0.0)), 60);
        // Rising is immediate.
        assert_eq!(c.step(Some(50.0), Some(0.0)), 100);
    }

    #[test]
    fn reboot_on_uptime_regress() {
        assert!(!board_rebooted(None, 5));
        assert!(!board_rebooted(Some(5), 5));
        assert!(!board_rebooted(Some(5), 9));
        assert!(board_rebooted(Some(9), 5));
    }

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f64) / f64::from(1u32 << 31)
        }
    }

    #[test]
    fn property_bounds_monotone_floor() {
        let mut g = Lcg(7);
        for _ in 0..2000 {
            let (a, b) = (g.next() * 90.0, g.next() * 90.0);
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            let floor = match (g.next() * 8.0) as u8 {
                0 => f64::NAN,
                1 => f64::INFINITY,
                2 => f64::NEG_INFINITY,
                3 => 100.0 + g.next() * 1000.0,
                4 => -g.next() * 50.0,
                _ => g.next() * 100.0,
            };
            let mut c1 = Controller::new(curve(), params());
            let mut c2 = Controller::new(curve(), params());
            let (x, y) = (
                c1.step(Some(lo), Some(floor)),
                c2.step(Some(hi), Some(floor)),
            );
            assert!(x <= y, "monotone: {lo} -> {x}, {hi} -> {y}");
            let floor = if floor.is_nan() { 100.0 } else { floor };
            let min = f64::from(params().min_percent).max(floor).min(100.0);
            assert!(f64::from(x) >= min && x <= 100 && y <= 100);
        }
    }

    #[test]
    fn property_noise_below_deadband_does_not_oscillate() {
        let mut g = Lcg(11);
        for _ in 0..200 {
            let base = 25.0 + g.next() * 30.0;
            let mut c = Controller::new(curve(), params());
            let mut prev = 0u8;
            for _ in 0..50 {
                // Noise span 1.5 C is below the 2 C deadband.
                let t = base + (g.next() - 0.5) * 1.5;
                let out = c.step(Some(t), Some(0.0));
                assert!(out >= prev, "output fell under bounded noise");
                prev = out;
            }
        }
    }
}
