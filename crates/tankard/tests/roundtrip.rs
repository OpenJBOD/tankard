//! Client against tank-mock: a real HTTP round trip.

use tank_mock::Mock;
use tankard::client::Client;

#[test]
fn status_round_trip() {
    let mock = Mock::start("secret").unwrap();
    let c = Client::new(&mock.url(), "secret\n", true, None).unwrap();
    let s = c.status().unwrap();
    assert_eq!(s.power.state, "on");
    assert_eq!(s.fan.speed_percent, 25);
    assert!(s.temperature.valid);
    let log = mock.log();
    assert_eq!(log.len(), 1);
    assert_eq!(
        (log[0].method.as_str(), log[0].path.as_str()),
        ("GET", "/api/status")
    );
    assert!(log[0].authorized);
}

#[test]
fn wrong_token_is_refused() {
    let mock = Mock::start("secret").unwrap();
    let c = Client::new(&mock.url(), "nope", true, None).unwrap();
    assert!(c.status().is_err());
    assert!(!mock.log()[0].authorized);
}

#[test]
fn plain_http_needs_opt_in() {
    assert!(Client::new("http://127.0.0.1:1", "t", false, None).is_err());
}
