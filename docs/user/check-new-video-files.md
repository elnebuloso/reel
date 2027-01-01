# How to check a folder of new video files

This is how you run reel over a folder by hand, for example over video files you just added: check, heal, write
chapters. For a run every night see [How to have reel check every night](check-every-night.md).

## What you need

- reel is installed, see [How to install or update reel](install-reel.md).
- You may write in the folder: reel puts a sidecar (`video.mp4.reel`) beside each video file and writes
  chapters into the video files.

## 1. See what would happen

```bash
reel run --dry-run /path/to/videos
```

`--dry-run` writes nothing. The first line names every setting and where it comes from; below it, video file by
video file, is what a real run would do.

Without further options reel sees `.mp4` only. If the folder holds other extensions, name each of them,
in this and every following command:

```bash
reel run --dry-run --ext mp4 --ext mkv /path/to/videos
```

To set this for a collection for good, write `ext = ["mp4", "mkv"]` into
[`.reel/config.toml`](configuration.md).

## 2. Run it

```bash
reel run /path/to/videos
```

If the folder has no `.reel/` yet, reel shows the plan and asks `Start? [y/N]`; with `--yes` it does not
ask. For each video file the run then does this:

1. **Check** up to the level `full`, with one line per video file: `✓ … healthy`, `✗` with the finding, or
   `⚠ … not fully checked` if there is a picture or sound track or a container that reel
   [cannot check](check-levels.md#what-the-levels-do-not-check).
2. **Heal**, if reel knows a remedy for the finding: the healed copy goes into `.repair/` and waits for
   you.
3. **Write chapters** into every healthy video file without chapters, a mark every five minutes.

A second run over the same folder checks only what is new, changed or due again. If nothing is, it is
done in seconds.

If you also want the output in a file:

```bash
mkdir -p ~/reel-logs
reel run /path/to/videos 2>&1 | tee ~/reel-logs/run-$(date +%F-%H%M).log
```

**Chapters in a copy instead of the original:** `--chapters copy` puts a copy with chapters into
`.chapters/` for each video file. It replaces the original only after `reel review`, and it takes as much space
as the video file.

```bash
reel run --chapters copy /path/to/videos
```

To set this for a collection for good, write `chapters = "copy"` into `.reel/config.toml`.

## 3. Read the result

The exit code says whether you have to do something:

| Code | Means |
|---|---|
| `0` | nothing new |
| `1` | have a look: a new finding, or a copy waiting for `reel review` |
| `2` | the run failed, for example because of the configuration, the lock or the disk |

The last line, `Next: …`, names the next step if there is one.

## 4. If reel reported something

```bash
reel status /path/to/videos          # overview, reads no video file
reel show /path/to/videos/video.mp4   # everything about one video file, every message with time and track
reel review /path/to/videos          # the waiting copies: y accepts, Enter leaves them waiting
```

A copy you accept in `reel review` replaces the video file for good; `reel undo` does not bring the old one
back.

If the pictures or the sound are damaged, reel cannot repair them. Get the video file from your backup and run
reel again.

## Take a change back

```bash
reel undo /path/to/videos/video.mp4
```

`undo` takes back the last change reel made in this video file, such as the chapters, and proves with the
checksum that the video file is byte for byte the old one again. After that reel treats the video file as changed: a
run checks it again before it gets chapters again.
