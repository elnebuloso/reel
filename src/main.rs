mod aac;
mod bitstream;
mod browser;
mod cabac;
mod chapters;
mod check;
mod checksum;
mod cli;
mod collection;
mod config;
mod copies;
mod due;
mod h264;
mod hevc;
mod mkv;
mod mp4;
mod output;
mod probe;
mod repair;
mod review;
mod run;
mod show;
mod sidecar;
mod status;
mod ts;
mod undo;
mod verify;
mod yaml;

use std::process::ExitCode;

use cli::Command;
use output::{Exit, Level, Mark, Output};

fn main() -> ExitCode {
    command().into()
}

/// Runs the command asked for; every command ends in the same three exit codes, see `Exit`.
fn command() -> Exit {
    let cli = cli::parse();
    let (name, talk) = match &cli.command {
        Command::Run(args) => ("run", &args.talk),
        Command::Check(args) => ("check", &args.walk.talk),
        Command::Chapters(args) => ("chapters", &args.walk.talk),
        Command::Repair(args) => ("repair", &args.walk.talk),
        Command::Review(args) => ("review", &args.talk),
        Command::Status(args) => ("status", &args.talk),
        Command::Browser(args) => ("browser", &args.talk),
        Command::Show(args) => ("show", &args.talk),
        Command::Undo(args) => ("undo", &args.talk),
    };
    if let Command::Run(args) = &cli.command {
        let output = if args.json {
            Output::on_stderr(talk.verbose, talk.quiet, cli.color)
        } else {
            Output::new(talk.verbose, talk.quiet, cli.color)
        };
        return run::run(args, &output);
    }
    let output = Output::new(talk.verbose, talk.quiet, cli.color);
    // A config with a mistake in it stops the command before it writes anything.
    let path = match &cli.command {
        Command::Check(args) => Some(&args.walk.path),
        Command::Chapters(args) => Some(&args.walk.path),
        Command::Repair(args) => Some(&args.walk.path),
        _ => None,
    };
    let config = match path.map(|path| config::for_path(path)).transpose() {
        Ok(config) => config.unwrap_or_default(),
        Err(why) => return stop(&output, &why),
    };
    if let Command::Check(args) = &cli.command {
        return check::run(args, &config, &output);
    }
    if let Command::Chapters(args) = &cli.command {
        let mode = config.chapters.or_option(args.mode());
        let in_place = mode.value == config::Mode::InPlace;
        if in_place {
            let head = format!(
                "chapters=in-place ({}) · changes the originals · the way back: reel undo FILE",
                mode.source.name()
            );
            output.log(Level::Info, Mark::Changing, &head);
        }
        return copies::write_copies(&args.walk, &config, &output, &chapters::WRITER, in_place);
    }
    if let Command::Repair(args) = &cli.command {
        let mode = config.repair.or_option(args.mode());
        let in_place = mode.value == config::Mode::InPlace;
        if in_place {
            let head = format!(
                "repair=in-place ({}) · changes the originals · the old ones wait in .reel/originals/ · the way back: reel undo FILE",
                mode.source.name()
            );
            output.log(Level::Info, Mark::Changing, &head);
            // The old originals wait in the collection's `.reel/`; without one, PATH is the root.
            let path = collection::folder_of(&args.walk.path);
            if let Ok(None) = config::find_root(path)
                && !args.walk.dry_run
                && let Err(error) = std::fs::create_dir(path.join(config::FOLDER))
            {
                return stop(&output, &format!("{}: {error}", path.display()));
            }
        }
        return copies::write_copies(&args.walk, &config, &output, &repair::WRITER, in_place);
    }
    if let Command::Review(args) = &cli.command {
        return review::run(args, &output);
    }
    if let Command::Status(args) = &cli.command {
        return status::run(args, &output);
    }
    if let Command::Browser(args) = &cli.command {
        return browser::run(args, &output);
    }
    if let Command::Show(args) = &cli.command {
        return show::run(args, &output);
    }
    if let Command::Undo(args) = &cli.command {
        return undo::run(args, &output);
    }
    stop(&output, &format!("{name}: not implemented yet"))
}

fn stop(output: &Output, why: &str) -> Exit {
    output.log(Level::Error, Mark::Broken, why);
    Exit::Failed
}
