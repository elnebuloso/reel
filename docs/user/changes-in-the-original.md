# Changes in the original

How does reel write chapters into a video file and heal one without leaving you with a copy, and why is
nothing lost along the way?

## Chapters in the original

`reel chapters PATH` and `reel run` write the chapters into the video file itself, without a copy and without
asking. If you would rather look first, use `--copy`, `reel run --chapters copy` or `chapters = "copy"` in
`.reel/config.toml`: reel then puts a copy into `.chapters/` that waits for `reel review`.

The media data does not move. An MP4 gets a new `moov` with the chapters at its end, and the old one becomes
`free`; a Matroska file gets `Chapters` at the end of its segment. The steps are ordered so that every state in
between is a video file ffmpeg 6.1 reads without a message. An interruption halfway therefore leaves nothing broken.

Before the first byte is written, the sidecar records under `undo` what the way back needs: the old length, the old
modification time, the checksum and every byte that will be overwritten. Afterwards reel reads the video file back
and compares: the chapters, every picture and sound sample in the same place, the structure without a finding, and
every byte outside the change unchanged. If any of this fails, reel puts the video file back at once, checks the
checksum and reports a red error.

```
→ chapters=in-place (option) · changes the originals · the way back: reel undo FILE
→ video.mp4  16 chapters written
✓ 16 chapters read · picture and sound byte-identical · structure without finding
```

The result of the last check stays valid after that, and the sidecar describes the new file including its
checksum.

## Healing in the original

A repair waits as a copy in `.repair/` by default, because it writes the whole container anew. With
`reel repair --in-place PATH` the repaired video file takes the place of the original, once it is checked without a
finding, at the level at which the finding was made (`structure` or `full`).

In the original only the recipes in `in-place-recipes` apply, by default those that only touch the wrapping. If a
video file needs another one, it gets a copy in `.repair/`, and reel says so in a yellow line.

The old original waits in `.reel/originals/` of the collection, at the same path as the video file below the root.
`reel run` deletes it once it has waited longer than `keep-originals`, 30 days by default. It takes as much space as
the video file; reel heals only as long as `keep-free` still stays free afterwards. Whoever deletes the file sooner
gives up the way back.

```
→ repair=in-place (option) · changes the originals · the old ones wait in .reel/originals/ · the way back: reel undo FILE
→ video.mp4  repair (timescale not set, [mjpeg] EOI missing) written
✓ structure check of the repaired video file without finding · the old original waits in .reel/originals/video.mp4 (1.4 GB)
```

The video file never loses its name along the way: the old original first gets a second name in `.reel/originals/`,
then the repaired video file takes its place. For this the video file has to be on the same disk as `.reel/`;
otherwise it stays unchanged, and reel says so.

## The way back

`reel undo FILE` takes back the last change; called again, the one before it. For chapters it puts the recorded
bytes back, for a repair the old original. The checksum proves that the video file is byte for byte the old one
again. If the video file was changed by something other than reel in the meantime, the way back would not lead to
the old video file, and reel leaves it alone.

There is no way back in three cases:

- You accepted a copy with `reel review`. It replaces the video file for good.
- The old original of a repair is gone, because `keep-originals` has passed or somebody deleted it.
- The sidecar was deleted. The ways back are in it.
