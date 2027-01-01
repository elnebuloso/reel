# Output

Every line begins with a symbol that carries its meaning; on a terminal a colour is added:

| Symbol | Colour | Means |
|---|---|---|
| `✓` | green | intact or done |
| `!` | yellow | waiting for you |
| `✗` | red | damaged, or an error |
| `→` | blue | reel changes something |
| `⚠` | yellow | no finding, but not fully checked |
| `·` | grey | skipped or unchanged |

What waits for you or is broken is coloured as a whole line, otherwise only the symbol is. At the end comes a
summary with at most one next step.

## Results

`reel check` with a finding:

```
✓ a.mp4  healthy (structure check, facts, new sidecar)
✗ b.mp4  [h264] Invalid NAL unit size (2147483647 > 3061).
✓ Checked 2 video files (structure) in 0.4 s

  ✗ new findings         1
  → sidecars created     2
  ✓ checked (structure)  1
  ✓ facts read           1

Next: reel repair /srv/videos  (1 new finding)
```

And if there is nothing to report, one line:

```
✓ All healthy. Nothing to do.
```

A video file with picture or sound tracks in a codec reel cannot check does not count as healthy but in a line of
its own, here beside a healthy video file:

```
⚠ a.mp4  not fully checked (structure check, facts, new sidecar) · reel cannot check track 1 (audio, ac3)
✓ d.mp4  healthy (structure check, facts, new sidecar)
✓ Checked 2 video files (structure) in 0.1 s

  → sidecars created     2
  ✓ checked (structure)  1
  ✓ facts read           2
  ⚠ not fully checked    1
```

For an AVI or WMV file, whose container reel cannot read, it says `reel cannot check the container (avi)`
instead, and `no facts` in the brackets before it.

This is not a finding and does not change the exit code; what is behind it is under
[What the levels do not check](check-levels.md#what-the-levels-do-not-check).

## Progress

During a run the terminal shows on stderr what reel is working on. Every video file that `check` or `run` begins to
read gets a line with time, size and step, which stays. Below it is a display that is redrawn every half second
and disappears at the end:

- at the top the number of video files, running time, bytes read, time left and, if there is one, the end of the
  budget,
- below that, for each video file in progress, its step (`full check`, `structure check`, `bitrot check`,
  `checksum`, `facts`, in `run` also `chapters` or `repair`), how far it is and since when.

```
12:00:05 ▶ Big Buck Bunny (2008)/Big Buck Bunny (2008).mp4 · 5.00 GB · full check
12:00:05 ▶ Sintel (2010)/Sintel (2010).mp4 · 3.30 GB · full check
✓ Sintel (2010)/Sintel (2010).mp4  healthy (full check, facts, new sidecar) · 9 min 36 s · 5.7 MB/s
→ 1/4 · 15 min 10 s · 7.20 GB/17.81 GB · about 21 min 30 s left
    Big Buck Bunny (2008)/Big Buck Bunny (2008).mp4  full check   38 %  1.90 GB/5.00 GB  since 12:00:05 · 15 min 10 s
```

The time left is calculated from the bytes read and appears as soon as the first ones are. A video file's line ends
with the duration and pace of the check.

## Without a terminal

On a terminal a video file's line appears as soon as the video file is done. Without one, in cron, in a pipe or in a
file, the lines come in the order as if one video file ran after the other, without colour and without the progress
display. Before the result of each video file reel works on, there is a line with its start:

```
2026-12-23T12:00:05+01:00 → Sintel (2010)/Sintel (2010).mp4  started · 3.30 GB · full check
2026-12-23T12:09:41+01:00 ✓ Sintel (2010)/Sintel (2010).mp4  healthy (full check, facts, new sidecar) · 9 min 36 s · 5.7 MB/s
```

## Options

- `-v` also names the video files there was nothing to do for; without it the summary only counts them.
- `-q` reports only warnings and errors.
- `--color auto|always|never` applies to every command. `auto` colours only a terminal, and not if `NO_COLOR` is
  set. To page through the output in colour: `reel check PATH --color always | less -R`.
