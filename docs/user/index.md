# reel handbook

For everyone who installs reel and has it check a video collection. The options of a command are also
listed by `reel COMMAND --help`.

## Guides

- [How to install or update reel](install-reel.md) – install the latest release, or build it
  yourself (how-to)
- [How to check a folder of new video files](check-new-video-files.md) – `reel run` by hand: look at the plan, run
  it, read the result, take a change back (how-to)
- [How to have reel check every night](check-every-night.md) – `reel run` as a systemd timer or from
  cron (how-to)

## Look up

- [Commands](commands.md) – what each command does, `reel browser` with its page included, with defaults,
  budget and exit codes (reference)
- [Configuration](configuration.md) – every key of `.reel/config.toml` with its default (reference)
- [The sidecar](sidecar.md) – what is in `video.mp4.reel`, and what to mind when moving or deleting
  (reference)
- [Output](output.md) – symbols, colours, summary and progress display (reference)
- [Speed](speed.md) – times and damage found compared with ffmpeg 6 to 9, and how `--jobs` behaves
  (reference)

## Background

- [About the check levels](check-levels.md) – why there are four, when a video file is due again and what
  stays unchecked (explanation)
- [Changes in the original](changes-in-the-original.md) – how chapters and repairs get into a video file, and
  how `reel undo` leads back (explanation)
