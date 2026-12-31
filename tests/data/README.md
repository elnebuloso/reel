# Test data

`one-second.mp4` — one second of h264 video, 128x72, no audio, no chapters, 3022 bytes. Generated
with ffmpeg 6.1.1.

`one-second-with-subtitles.mp4` — the same second with one `mov_text` track added. The null output
ffmpeg decodes into has no encoder for subtitles, so a film carrying them is where a wrong
command line turns every healthy file into a finding.

`one-second-of-motion.mp4` — one second of moving h264 with b-frames, 320x180, 19565 bytes. Bent
bytes in a still picture make the decoder shout; here it repairs what it can and only whispers,
which is the damage a run on the quiet log level walks straight past.

`fifth-of-a-second-with-sound.ts` — a fifth of a second of h264 and aac in a transport stream, 5828
bytes. Written twice in a row it becomes a stream whose timestamps start over halfway through and
whose packet counters break with them: damage that looks like an intact file from the outside. It
has a second job in the tests of `reel chapters`, where it is the container that does not keep chapter marks —
replacing this file breaks tests in two places.

`one-second-of-motion.mkv` — the same moving second as hevc in matroska, 24674 bytes. The second
container and the second codec this check has been measured against, and the one that showed where
it stops: bent bytes in the picture change what the decoder puts out and the hevc decoder says
nothing about it at any level. What catches damage here is the demuxer, and only where the damage
also breaks an element of the container.

`one-second-with-timecode.mp4` — one second of h264 with a `tmcd` track beside it, 5153 bytes. What
a film out of a cutting program looks like: a track ffmpeg knows no format to write, which made
ffmpeg refuse the whole copy over something that is neither picture nor sound.

`one-second-with-cover.mp4` — the first second again with a 32x32 jpeg attached as cover art, 3276
bytes. A film out of a recording tool looks like this, and the attached picture is the track
`reel repair` never carries over: a complaint about a truncated cover is answered by not writing it. ffmpeg 6.1 says
`stream 0, timescale not set` and `[mjpeg] EOI missing, emulating` of this whole cover all the
same, and so does reel's `verify`.

`one-second-with-chapters.mp4` — the first second again with two chapters, 3656 bytes. ffmpeg
writes them twice, as Nero `chpl` and as a text track named in `tref`/`chap`; the tests in
`src/mp4.rs` rename either box to `free` to see each source alone. Added for reel, so the values
it is measured against live in `src/mp4.rs`.

`one-second-cavlc.mp4` — the moving second again, coded with CAVLC instead of CABAC, 19916 bytes.
`one-second-interlaced.mp4` — the moving second as MBAFF interlaced 4:2:2 10 bit, 22183 bytes. Both
added for reel, whose `verify` parses every macroblock and needs the other entropy coder, field
macroblock pairs and the second chroma format to see each path through the syntax once. Bent at
half its size the CAVLC film makes ffmpeg say `mb_type 1794 in B slice too large at 3 2`.

`one-second-with-sound.mp4` — the first second again with a second of stereo AAC-LC at 48 kHz
beside it, 16156 bytes. Added for reel, whose `verify` parses every AAC frame to its last code:
bursts of noise on a tone that die away eight times a second, nearly alike in both channels, make
ffmpeg's encoder reach for short windows, TNS, intensity and mid/side stereo, noise substitution
and escape codes. Bent at byte 2800 for four bytes it makes ffmpeg say `invalid band type`.

`one-second-he-aac.mp4`, `one-second-he-aac-v2.mp4` — the first second with HE-AAC at 48 kHz beside
it, 9532 and 7090 bytes. Added for reel, whose `verify` parses the SBR data too: the first is stereo
at 40 kbit/s, the second mono with Parametric Stereo at 24 kbit/s, both made of tones, one of them
rising, and bursts of noise, all synthetic. Bent for four bytes at 3069 the first makes ffmpeg say
`env_facs_q 254 is invalid`, at 4887 `Start frequency border too high: 33`; the second at 3339
`illegal iid`. ffmpeg's own encoder writes no HE-AAC, so they come from `fdkaac` 1.0.0 with
`libfdk-aac2` 2.0.2 as Debian ships it in non-free; Ubuntu's package of that name is built without
SBR and answers `unsupported profile`.

`one-second-with-chapters.mkv` — a second of moving h264 with b-frames, 128x72, beside the sound
of `one-second-with-sound.mp4`, one subrip subtitle and the two chapters of
`one-second-with-chapters.mp4`, in matroska, 19940 bytes. Added for reel, whose matroska reader
counts each kind of track and the chapters, and hands out the frames with their timestamps; the
tests in `src/mkv.rs` bend chapter starts and UIDs, move the chapters behind the clusters and make
the cluster's size unknown, each measured once against ffprobe.

`one-second-hevc.mp4`, `one-second-hevc-444.mkv`, `fifth-of-a-second-hevc.ts` — the moving
second as HEVC three more times, 29952, 21841 and 8460 bytes. Added for reel, whose `verify`
parses every coding tree unit of HEVC too: the first is Main in an `hvc1` track, two slices to a
picture in wavefront rows, with transform skip, lossless coding units, asymmetric partitions,
weighted prediction and scaling lists; the second 4:4:4 at 10 bits without wavefronts, with
constrained intra prediction; the third 4:2:2 at 10 bits in a transport stream that repeats its
parameter sets in the stream. Bent in their picture data where `src/verify.rs` bends them, the
first two make reel's deep check say `error while decoding CTB` — and ffmpeg 6.1 nothing at
all, on any log level.

`one-second-with-ac3.mp4`, `one-second-mpeg2-with-mp3.mkv`, `fifth-of-a-second-with-dts.m2ts` —
films with tracks reel has no checker for, one in each container, 11706, 20360 and 18432 bytes.
Added for reel, which names such a track instead of counting the film as healthy: the first second
with AC-3 beside it; MPEG-2 picture and MP3 sound, so not one track is checked; and h264 with DTS as
a Blu-ray carries it, in packets of 192 bytes, where only the registration `HDMV` of the program
says that stream type 0x82 is DTS.

`one-second.avi`, `one-second.wmv` — one second of picture and sound in AVI (MPEG-4 Part 2, MP3) and
in ASF (WMV 8, WMA 2), 31564 and 26501 bytes. Added for reel, which has no reader for either
container: it knows them by their first bytes and calls the film not fully checked, not damaged.

No test runs `ffmpeg` or `ffprobe`. What the tests expect was measured with them once and is written
into the tests.

Regenerate with:

```bash
ffmpeg -f lavfi -i testsrc=duration=1:size=128x72:rate=25 -c:v libx264 one-second.mp4
printf '1\n00:00:00,000 --> 00:00:01,000\nsubtitle\n\n' > one.srt
ffmpeg -i one-second.mp4 -i one.srt -c copy -c:s mov_text one-second-with-subtitles.mp4
ffmpeg -f lavfi -i testsrc=duration=0.2:size=128x72:rate=25 -f lavfi -i sine=duration=0.2 \
  -c:v libx264 -c:a aac -f mpegts fifth-of-a-second-with-sound.ts
ffmpeg -f lavfi -i testsrc2=duration=1:size=320x180:rate=25 \
  -c:v libx264 -preset veryfast -b:v 200k -bf 3 -g 50 one-second-of-motion.mp4
ffmpeg -f lavfi -i testsrc=duration=1:size=128x72:rate=25 -c:v libx264 \
  -timecode 00:00:00:00 one-second-with-timecode.mp4
ffmpeg -f lavfi -i color=c=red:s=32x32 -frames:v 1 cover.jpg
ffmpeg -i one-second.mp4 -i cover.jpg -map 0 -map 1 -c copy \
  -disposition:v:1 attached_pic one-second-with-cover.mp4
ffmpeg -f lavfi -i testsrc2=duration=1:size=320x180:rate=25 \
  -c:v libx265 -preset ultrafast -x265-params log-level=none -b:v 200k -bf 3 -g 50 \
  one-second-of-motion.mkv
ffmpeg -f lavfi -i testsrc2=duration=1:size=320x180:rate=25 \
  -c:v libx264 -preset veryfast -b:v 200k -bf 3 -g 50 -coder 0 one-second-cavlc.mp4
ffmpeg -f lavfi -i testsrc2=duration=1:size=320x180:rate=25 -c:v libx265 -preset slow -b:v 200k \
  -bf 3 -g 50 -tag:v hvc1 -x265-params "log-level=none:slices=2:wpp=1:tskip=1:cu-lossless=1:\
amp=1:rect=1:weightb=1:scaling-list=default:rdoq-level=2:limit-tu=0:tu-intra-depth=3:\
tu-inter-depth=3:max-merge=5:ref=4" one-second-hevc.mp4
ffmpeg -f lavfi -i testsrc2=duration=1:size=320x180:rate=25 -c:v libx265 -preset medium -b:v 200k \
  -bf 3 -g 50 -pix_fmt yuv444p10le \
  -x265-params "log-level=none:wpp=0:slices=1:tskip=1:cu-lossless=1:constrained-intra=1:sao=1" \
  one-second-hevc-444.mkv
ffmpeg -f lavfi -i testsrc2=duration=0.2:size=320x180:rate=25 -c:v libx265 -preset fast -b:v 200k \
  -bf 2 -g 50 -pix_fmt yuv422p10le -x265-params "log-level=none:repeat-headers=1:aud=1" \
  -f mpegts fifth-of-a-second-hevc.ts
ffmpeg -f lavfi -i testsrc2=duration=1:size=320x180:rate=25 \
  -c:v libx264 -preset veryfast -b:v 200k -bf 3 -g 50 -pix_fmt yuv422p10le \
  -x264-params interlaced=1 one-second-interlaced.mp4
ffmpeg -i one-second.mp4 -f lavfi -i "aevalsrc=(0.5*sin(300*2*PI*t)+0.3*(random(0)-0.5))*exp(-30*mod(t\,0.125))|(0.45*sin(300*2*PI*t)+0.25*(random(0)-0.5))*exp(-30*mod(t\,0.125)):s=48000:d=1" \
  -map 0:v -map 1:a -c:v copy -c:a aac -b:a 96k -shortest one-second-with-sound.mp4
ffmpeg -f lavfi -i "aevalsrc=(0.4*sin(300*2*PI*t)+0.2*sin(7000*2*PI*t)*gt(t\,0.5)+0.4*(random(0)-0.5)*exp(-30*mod(t\,0.21)))|(0.4*sin(900*2*PI*t*(1+t))+0.4*(random(1)-0.5)*exp(-20*mod(t\,0.16))):s=48000:d=1" \
  -c:a pcm_s16le he.wav
fdkaac -p 5 -b 40000 he.wav -o he.m4a
fdkaac -p 29 -b 24000 he.wav -o he2.m4a
ffmpeg -i one-second.mp4 -i he.m4a -map 0:v -map 1:a -c copy -map_metadata -1 -shortest \
  one-second-he-aac.mp4
ffmpeg -i one-second.mp4 -i he2.m4a -map 0:v -map 1:a -c copy -map_metadata -1 -shortest \
  one-second-he-aac-v2.mp4
printf ';FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=500\ntitle=One\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=500\nEND=1000\ntitle=Two\n' > chapters.txt
ffmpeg -i one-second.mp4 -i chapters.txt -map 0 -map_metadata 1 -map_chapters 1 -c copy \
  one-second-with-chapters.mp4
ffmpeg -f lavfi -i testsrc2=duration=1:size=128x72:rate=25 -i one-second-with-sound.mp4 -i one.srt \
  -i chapters.txt -map 0:v -map 1:a -map 2 -map_chapters 3 -c:v libx264 -preset veryfast -bf 3 \
  -g 50 -b:v 50k -c:a copy -c:s srt one-second-with-chapters.mkv
ffmpeg -i one-second.mp4 -f lavfi -i sine=duration=1:sample_rate=48000 -map 0:v -map 1:a \
  -c:v copy -c:a ac3 -b:a 64k one-second-with-ac3.mp4
ffmpeg -f lavfi -i testsrc=duration=1:size=128x72:rate=25 \
  -f lavfi -i sine=duration=1:sample_rate=48000 -c:v mpeg2video -b:v 100k \
  -c:a libmp3lame -b:a 32k one-second-mpeg2-with-mp3.mkv
ffmpeg -f lavfi -i testsrc=duration=0.2:size=128x72:rate=25 \
  -f lavfi -i sine=duration=0.2:sample_rate=48000 -c:v libx264 -c:a dca -strict -2 -b:a 384k \
  -ac 2 -mpegts_m2ts_mode 1 -f mpegts fifth-of-a-second-with-dts.m2ts
ffmpeg -f lavfi -i testsrc=duration=1:size=128x72:rate=25 \
  -f lavfi -i sine=duration=1:sample_rate=48000 -c:v mpeg4 -b:v 50k \
  -c:a libmp3lame -b:a 32k one-second.avi
ffmpeg -f lavfi -i testsrc=duration=1:size=128x72:rate=25 \
  -f lavfi -i sine=duration=1:sample_rate=48000 -c:v wmv2 -b:v 50k \
  -c:a wmav2 -b:a 32k one-second.wmv
```

`testsrc2` and the b-frames are what make the moving films useful: a still test pattern is so easy to
decode that any damage in it is loud. Which byte to bend for a quiet one is a matter of trying.

The sound track carries the timestamp case: with picture alone ffmpeg smooths the jump over and
the muxer stays quiet.

The exact bytes do not matter, but the values asserted in the tests do — adjust
them together with the file.

`sidecars/everything.yaml` — written once by PyYAML `safe_dump(data, sort_keys=False,
allow_unicode=True)` for a dict covering every scalar style, quoting rule and line wrap the emitter
in `src/yaml.rs` ports. reel has to read it and write it back byte for byte; no test
runs Python.

`one-second-faststart.mp4` — `one-second-with-sound.mp4` with its `moov` in front of the media data,
16156 bytes, written with `ffmpeg -c copy -movflags +faststart`. Added for reel, whose chapters in
the original turn that `moov` into a `free` box and append a new one: the layout of most films out
of a muxer, where a step in between hides the media data behind a `free` box reaching past it.
