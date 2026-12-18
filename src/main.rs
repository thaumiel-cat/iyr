mod app;
mod cli;
mod estimate;
mod export;
mod lens;
mod libraw;
mod metadata;
mod params;
mod pipeline;

use clap::Parser;

fn main() -> anyhow::Result<()> {
    let args = cli::Cli::parse();
    match args.command {
        Some(cli::Command::Info { files, json }) => cli::info(&files, json),
        Some(cli::Command::Convert(c)) => cli::convert(c),
        Some(cli::Command::Open { path }) => app::run(path),
        None => app::run(args.path),
    }
}
