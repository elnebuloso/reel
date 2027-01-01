# The sidecar `video.mp4.reel`

Beside each video file is a small text file (YAML) with everything reel knows about it. It is named like the video
file with `.reel` added. Only reel writes it; `reel show FILE` shows its content in readable form.

```yaml
reel: 1
file:
  size: 1354714098
  mtime: '2026-12-22T15:24:20Z'
  checksum:
    algorithm: xxh3-128
    value: 0123456789abcdef0123456789abcdef
    at: '2026-12-23T10:00:00Z'
facts:
  at: '2026-12-23T10:00:01Z'
  version: 1
  tool: reel 0.1.0
  duration: 4663
  codec: h264
  width: 1280
  height: 720
  audio: 1
  subtitles: 0
  chapters: 0
health:
  at: '2026-12-23T10:00:00Z'
  version: 3
  tool: reel 0.1.0
  level: full
  seconds: 86.2
history:
- at: '2026-12-23T10:00:00Z'
  did: check
  level: full
```

## Blocks

| Block | Content |
|---|---|
| `reel` | version of the format, `1` today |
| `file` | size, modification time and checksum of the file that everything else is about |
| `facts` | length in seconds, codec, picture size, number of sound and subtitle tracks and of chapters |
| `health` | the last check: when, with what, at which level |
| `chapters`, `repair` | the last change reel made in the original |
| `undo` | what `reel undo` needs to take changes in the original back |
| `history` | the last ten checks and changes, oldest first |

`facts` and `health` count only as long as size and modification time in `file` match the file. Otherwise the video
file is treated as changed and checked again. Times are UTC.

## Fields of `health`

| Field | Meaning |
|---|---|
| `at`, `tool` | when and with which version it was checked |
| `version` | version of the check; if it is older than that of the installed reel, reel checks the video file again |
| `level` | [check level](check-levels.md): `structure` or `full`, `bitrot` only for a finding at that level |
| `seconds` | how long the check took; if several video files ran at once, this video file's share of the time |
| `error`, `messages` | the finding and all messages; without `error` no damage was found |
| `unchecked` | tracks or container reel cannot check |

## Handling the file

- **Moving or renaming a video file:** Take the sidecar along and give it the new name. The modification time of the
  video file has to stay the same.
- **Sidecar deleted:** The video file counts as never checked, and `reel undo` no longer has a way back.
- **Video file deleted:** The next `reel check` or `reel run` removes the sidecar left behind.
- **Sidecar broken:** reel sets it aside as `video.mp4.reel.broken` and says so; `reel check` checks the video file
  again.
- **Written by a newer reel:** reel reports `written by a newer reel – update reel` and leaves the file unchanged.
