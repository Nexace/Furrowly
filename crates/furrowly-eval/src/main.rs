use clap::Parser;

/// Offline retrieval evaluation for Furrowly search runs.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {}

fn main() {
    let _ = Cli::parse();
}
