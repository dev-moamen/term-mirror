use clap::Parser;

use term_mirror::app;
use term_mirror::cli::Cli;

fn main() {
    let cli = Cli::parse();
    if let Err(err) = app::run(cli) {
        // Diagnostics go to stderr only; stdout is reserved for frames.
        eprintln!("term-mirror: error: {err:#}");
        std::process::exit(1);
    }
}
