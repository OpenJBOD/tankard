use clap::Parser;

fn main() -> std::process::ExitCode {
    tankard::cli::run(tankard::cli::Cli::parse())
}
