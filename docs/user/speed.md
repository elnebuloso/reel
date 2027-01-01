# Speed

How long reel takes for a video file, compared with the ffmpeg call that checks equally deep, and how much
damage both report.

Measured on 2026-12-25 on an Intel Core i5-3570K (4 cores, 20 GB RAM). The times are the median of 5 runs,
for `full` and for decoding of 3. The video files were in memory (page cache); from a disk or a network share the
time to read them comes on top. ffmpeg 6.1.1 is the package from Ubuntu, the newer ones are ready-made
builds from the project [FFmpeg-Builds](https://github.com/BtbN/FFmpeg-Builds). The video file is
[Big Buck Bunny](https://www.bigbuckbunny.org), © 2008 Blender Foundation, CC BY 3.0, repeated to the
length given. `make bench` repeats the measurement.

## A new video file

In brackets: how many times longer ffmpeg takes than reel.

H.264 with AAC 5.1, 720p, 30 minutes, 1.25 GB:

| reel | Time | ffmpeg call | 6.1.1 | 7.1.5 | 8.1.3 | 9.1 |
|---|---:|---|---:|---:|---:|---:|
| `check --level full` | 11.8 s | decode | 62.0 s (5.3x) | 44.8 s (3.8x) | 44.9 s (3.8x) | 46.1 s (3.9x) |
| `check` (`structure`) | 0.25 s | unpack | 3.95 s (15.7x) | 1.49 s (6.0x) | 1.49 s (5.9x) | 1.56 s (6.2x) |
| `check --level changed` | 5 ms | `ffprobe` | 105 ms (19.4x) | 37 ms (6.9x) | 41 ms (7.6x) | 43 ms (7.9x) |

HEVC with AAC 5.1, 720p, 11 minutes, 1.01 GB:

| reel | Time | ffmpeg call | 6.1.1 | 7.1.5 | 8.1.3 | 9.1 |
|---|---:|---|---:|---:|---:|---:|
| `check --level full` | 26.1 s | decode | 83.1 s (3.2x) | 78.8 s (3.0x) | 77.4 s (3.0x) | 69.8 s (2.7x) |
| `check` (`structure`) | 0.20 s | unpack | 1.49 s (7.4x) | 0.60 s (3.0x) | 0.60 s (3.0x) | 0.66 s (3.3x) |
| `check --level changed` | 5 ms | `ffprobe` | 98 ms (18.1x) | 26 ms (4.7x) | 28 ms (5.1x) | 28 ms (5.1x) |

Decode is `ffmpeg -i FILE -map 0 -f null -`, unpack is `ffmpeg -i FILE -map 0 -c copy -f null -`. When
decoding, ffmpeg builds every picture; reel only reads the syntax of the bitstream.

## A known video file

| Step | H.264, 1.25 GB | HEVC, 1.01 GB |
|---|---:|---:|
| `check --level bitrot`: content against the checksum | 0.23 s | 0.18 s |
| `check --level changed`: size and modification time | 5 ms | 5 ms |

## Damage found

500 clips of five seconds (H.264 as `.mp4`, `.mkv` and `.ts`, HEVC as `.mp4`), each damaged in one place.
Counted is how many of them are reported, for ffmpeg including warnings. The versions 6.1.1 to 9.1 differ
by at most one clip.

| Damage | Clips | `structure` | ffmpeg unpack | `full` | ffmpeg decode |
|---|---:|---:|---:|---:|---:|
| one bit flipped | 100 | 1 | 3 | 73 | 54–55 |
| 16 bytes overwritten | 100 | 3 | 4 | 95 | 77 |
| 4 kB block zeroed | 100 | 60 | 34 | 100 | 82 |
| 1000 bytes missing | 100 | 100 | 100 | 100 | 100 |
| end cut off | 100 | 77 | 77 | 99 | 98 |
| **all** | **500** | **241** | **218** | **467** | **411–412** |

- 55 clips are reported only by `full`, none only by ffmpeg when decoding.
- 29 clips are reported only by `structure`, 6 only by ffmpeg when unpacking. `full` reports these 6.
- 33 clips are reported neither by `full` nor by ffmpeg.

reel's numbers in this table come from a second run on the same day.

## Several video files at once

- `--jobs N` checks up to N video files per disk at once. The default is `jobs` from the
  [configuration](configuration.md), and without it one video file per core. Video files on different disks always
  run side by side.
- A video file starts beside others only if all video files in progress together fit into half of the free memory.
  If a container or a systemd service limits the memory, its limit counts. The first video file always starts.
- A single video file uses several cores, too.
- `jobs = 1` checks the video files of a disk one after the other, for example to spare a spinning disk.
