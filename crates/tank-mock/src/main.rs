//! Run the mock as a server for contract checks: binds an ephemeral loopback
//! port, prints its URL on the first stdout line, and serves until killed.
//! Requests need `Authorization: Bearer contract-token`.

fn main() -> std::io::Result<()> {
    let mock = tank_mock::Mock::start("contract-token")?;
    println!("{}", mock.url());
    loop {
        std::thread::park();
    }
}
