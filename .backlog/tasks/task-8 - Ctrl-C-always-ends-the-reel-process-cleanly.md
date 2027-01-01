---
id: TASK-8
title: Ctrl-C always ends the reel process cleanly
status: Done
assignee: []
created_date: '2027-01-01T01:45:47Z'
updated_date: '2027-01-01T01:55:37Z'
field_updated_at:
  status: '2027-01-01T01:55:37.295Z'
  content: '2027-01-01T01:55:37.295Z'
labels: []
dependencies: []
priority: high
type: bug
ordinal: 8000
workflow_history:
  - at: '2027-01-01T01:45:49Z'
    status: In Progress
  - at: '2027-01-01T01:55:37Z'
    from: In Progress
    status: Done
    checked: {ac: [1, 2, 3, 4]}
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
A single Ctrl-C during `reel run` only sets a flag, and long stretches never look at it, so the run goes on for a long time on a network share and further presses change nothing. Every stretch that reads a collection or a whole video file has to look at the flag. `verify::VERSION` stays as it is: the check finds nothing new.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [x] #1 One Ctrl-C or SIGTERM ends `reel run`, `reel chapters` and `reel repair` within seconds, whatever they are doing
- [x] #2 Nothing half-done stays behind: no partial copy, no held lock, no sidecar entry from a read that was given up
- [x] #3 A video file whose chapters were written but not yet proven is put back as it was
- [x] #4 Ctrl-C at the question of the first run ends it at once
<!-- AC:END -->

## Final Summary

<!-- SECTION:FINAL_SUMMARY:BEGIN -->
Every long read looks at the interruption flag: the look ahead of the check, the MKV and TS walk, the sidecar and folder walks, checksums, and the proof of chapters and repairs. A checksum given up behind a finished check was recorded as damage ("[reel] operation interrupted"); it no longer is. Chapters not yet proven are put back. Measured on two films of 1 GB each: 8-10 s before, 0.05 s after. 58 runs, 57 of them aborted at varying moments: no damaged file, no wrong sidecar, every change undone byte for byte. verify::VERSION stays: the check finds nothing new. Not tested on a network share.
<!-- SECTION:FINAL_SUMMARY:END -->
