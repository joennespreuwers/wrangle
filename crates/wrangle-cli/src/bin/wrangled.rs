//! The Wrangle daemon, shipped with the CLI so `cargo install wrangle`
//! installs both. See the `wrangled` crate.

fn main() -> std::process::ExitCode {
    wrangled::main()
}
