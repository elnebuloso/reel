# About the check levels

Why does reel check in four levels instead of once, thoroughly? When is a video file due again, and what stays
unchecked?

## Thorough is expensive, bit rot is silent

A check that reads every frame down to its last syntax element takes 12 to 26 seconds for a video file of a good
1 GB, depending on the codec. For a thousand such video files that is 3 to 7 hours, and the time to read them
from the disk comes on top. So it seems natural to do it once per video file and never read the video file again as
long as its size and modification time stay the same.

But that is exactly how a video file rots unnoticed: a bit flips on the disk, size and modification time stay,
and the damage only shows when the backup has already taken it over.

reel therefore divides the work into levels. Each finds what the one before it finds, and more:

- **`changed`** reads only size and modification time, milliseconds per video file. This is how new and changed
  video files are noticed.
- **`bitrot`** reads every byte and compares it with the checksum an earlier check recorded. It is as fast
  as the disk delivers, and finds a video file that has changed although its size and modification time have
  not.
- **`structure`** reads the container, the parameter sets and the header of every slice and every audio
  frame, and takes the checksum in the same pass. It finds broken wrapping and broken headers and is
  hardly slower than the disk reads. `reel check` goes this far unless told otherwise.
- **`full`** reads every frame down to its last syntax element and finds most bit errors in picture and
  sound. An error after which the bitstream is still valid goes unnoticed. `reel run` checks everything
  due up to this level unless told otherwise.

Times and damage found, compared with ffmpeg, are under [Speed](speed.md).

## When a video file is due again

A video file that was never checked or has changed is due at every level. A video file already checked is due again
every 30 days at `bitrot`, and at `structure` and `full` only once it changes. You can change this under
`[intervals]` in `.reel/config.toml`.

The idea behind these defaults: comparing the checksum every month is what RAID arrays and ZFS pools know
as scrubbing. It finds a rotten video file while the backups still have it intact. Running `structure` and
`full` again over identical bytes would find nothing new, and the comparison already proves that the bytes
are identical.

If a new version of reel finds more than the old one, the checks of the old one no longer count: `reel run`
checks these video files again by itself, in the same order as changed ones. Until then `reel status` counts
them under `checked by an older reel`, separate from those never checked (`not checked`). A video file with an
old finding stays `damaged` until it is checked again.

If several levels are due, the deepest one applies. Video files never checked come first, then changed ones, then
those whose last check is longest ago. This way a run with a budget works through the collection over
several nights and always begins with the most urgent.

A video file with a finding is not read again until it changes. The finding is an answer about exactly this file;
reading it once more would give the same answer. Once you replace the video file, for example with an intact one
from your backup or with a healed copy through `reel review`, it is due again.

## What the levels do not check

`structure` and `full` read only tracks in H.264, HEVC and AAC. There, `full` reports more damage than
ffmpeg in our comparison ([numbers](speed.md#damage-found)). reel does not read tracks in other codecs,
such as MPEG-2, AC-3, DTS or MP3; for them only the container and the checksum over the whole file remain.

In HE-AAC, `full` also reads the SBR data including Parametric Stereo. The extension "Enhanced SBR" is
skipped without a message, because it is allowed.

`reel check`, `reel run` and `reel status` therefore do not count a video file with such a picture or sound
track as healthy but in the line `⚠ not fully checked`, in every run. This is not a finding, and the exit
code stays `0`: AC-3 and DTS are common in video collections, and a `1` that nobody can do anything about
would hide real findings.

Which track it is, is said in the video file's line during the check, and later by `reel status -v` or
`reel show FILE`. If such a video file has a finding, it counts there. Subtitles, timecode tracks, covers and the
pictures of a chapter list do not count as unchecked.

The same goes for an AVI or WMV file that you include with `--ext` or with `ext` in the configuration: reel
cannot read these containers. It recognises them by their first bytes, not by the extension, and calls them
`avi` and `asf` (the container of WMV). `structure` and `full` only take their checksum, and `bitrot`
compares it as with any video file. Length, tracks and chapters stay unknown; `reel chapters` and `reel repair`
leave the file alone. Whether such a file is damaged, reel cannot say.

reel does not build pictures; it only reads the syntax of the bitstream. It cannot find damage that only
shows once a decoder reconstructs the pictures. In return the check is faster than decoding and needs no
other program.

How to run the levels every night: [How to have reel check every night](check-every-night.md).
