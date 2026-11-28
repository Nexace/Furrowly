use clap::Parser;

/// Furrowly command-line interface.
#[derive(Parser)]
#[command(name = "furrowly", version)]
struct Cli {}

fn main() {
    let _ = Cli::parse();
}
