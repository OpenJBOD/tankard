//! `tank-mock [token]`: serve the mock on an ephemeral loopback port until killed.

fn main() {
    let token = std::env::args().nth(1).unwrap_or_else(|| "mock".into());
    let mock = tank_mock::Mock::start(&token).expect("bind");
    println!("tank-mock listening on {}", mock.url());
    loop {
        std::thread::park();
    }
}
