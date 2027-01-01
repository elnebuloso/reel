<p align="center">
  <img src="logo.png" alt="" width="128">
</p>

<h1 align="center">reel</h1>

<p align="center">
  <strong>Tells you whether your video collection is still healthy,<br>
  before the backup takes over a damage.</strong>
</p>

<p align="center">
  <a href="https://github.com/elnebuloso/reel/releases">Releases</a> ·
  <a href="docs/user/index.md">Handbook</a> ·
  <a href="docs/user/install-reel.md">Installation</a>
</p>

<p align="center">
  <img src="docs/images/browser-overview.png" width="900"
       alt="reel browser: a ring shows that 547 of 583 video files are healthy and 3 are damaged, beside it the files that need attention, the age of the last checks and the nightly runs">
</p>

<p align="center"><sub><code>reel browser</code> with a demo collection</sub></p>

reel fully checks video files in H.264 and HEVC with sound in AAC. Other tracks, such as AC-3 or DTS, it
openly calls `not fully checked` instead of healthy. reel does not replace a backup: it finds the
damage, and the intact video file comes back from your backup. It can only mend the wrapping of a video file,
not broken pictures.

## Why reel

Files break silently. A bit flips on the disk, size and date stay the same, and nobody notices until
somebody watches the video file. By then the backup has often taken over the damage.

Media servers play video files and backups copy them; whether a video file is still intact is not their job.
ffmpeg can check a video file, but for a collection you would need a script of your own that knows what has
been checked, what has changed, what is new and what is due tonight. That is what reel does.

- **Simple.** `reel run` does what is due. `reel status` says how things stand and what to do next, and
  `reel browser` shows it as a page.
- **Remembers.** What reel knows about a video file is in a small text file beside it, `video.mp4.reel`. There
  is no database and no service.
- **Stays out of the way.** A run takes the time you give it, at low priority, and the next run goes on
  where it ended.
- **Careful.** Picture and sound stay untouched when reel writes chapters into a video file, and `reel undo`
  takes a change in the original back. Repairs wait as a copy until you say yes. A copy you accept with
  `reel review` replaces the video file for good.
- **One binary.** reel reads containers and bitstreams itself, in Rust. It needs neither `ffmpeg` nor
  `ffprobe`.

## Try it

```bash
reel run --dry-run /path/to/videos   # what would happen; writes nothing
reel run /path/to/videos             # check, heal, write chapters
reel status /path/to/videos          # how the collection stands; reads no video file
reel browser /path/to/videos         # the same as a page in the browser; changes nothing
```

By default, `reel run` writes chapters, a mark every five minutes, into healthy video files that have none.
`--chapters copy` puts them into a copy instead, `--chapters off` leaves them out.

Without further options reel looks for `.mp4` only; `--ext mp4 --ext mkv` names others.

## reel and ffmpeg

reel does not convert, cut or play, and it is not meant to replace ffmpeg. ffmpeg is the yardstick for
how thorough the check is: of 500 clips damaged on purpose, reel's full check reports 467, and
decoding with ffmpeg 9.1 reports 412. Times and details are under [Speed](docs/user/speed.md).

## Installation

There is a ready-made binary for Linux on x86_64. This installs the latest release as
`/usr/local/bin/reel`; run it again to update:

```bash
curl -fsSL https://github.com/elnebuloso/reel/releases/latest/download/install.sh | bash
```

Other folders, a certain version and building it yourself: [How to install or update reel](docs/user/install-reel.md).

## Documentation

The [handbook](docs/user/index.md) covers checking a folder, running reel every night, the check
levels, all commands, the configuration and the measurements.

## Development

```bash
make build   # target/release/reel
make test    # the tests; they need no ffmpeg
make lint    # formatting and clippy
```

`make help` lists the other targets, among them `make bench`, which measures reel against ffmpeg.

## License

Copyright (C) 2026 the reel authors.

reel is free software under the GNU Lesser General Public License, version 2.1 or, at your option, any
later version ([LICENSE](LICENSE)), the same license as FFmpeg. It comes without any warranty.

reel is not a part of the FFmpeg project, but its checkers for H.264, HEVC and AAC and parts of its readers
for MP4, Matroska and MPEG-TS are derived from [FFmpeg](https://ffmpeg.org) 6.1.1. The files concerned name
their origin and FFmpeg's authors at the top. The YAML writer is derived from
[PyYAML](https://pyyaml.org) (MIT).
