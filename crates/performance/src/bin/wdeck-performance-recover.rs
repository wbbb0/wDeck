use std::{path::PathBuf, process::ExitCode};
use wdeck_performance::{recover, Options};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(path) = args.next().map(PathBuf::from) else {
        return usage();
    };
    let exclusive_fps = match args.next() {
        None => false,
        Some(flag) if flag == "--exclusive-fps" && args.next().is_none() => true,
        _ => return usage(),
    };
    match recover(Options::from_environment(path, exclusive_fps)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("wDeck performance recovery: {error}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("Usage: wdeck-performance-recover ABSOLUTE_JOURNAL [--exclusive-fps]");
    ExitCode::from(2)
}
