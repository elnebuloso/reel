---
id: TASK-7
title: Call films video files in everything a user reads
status: Done
assignee: []
created_date: '2027-01-01T00:51:03Z'
updated_date: '2027-01-01T00:57:13Z'
field_updated_at:
  status: '2027-01-01T00:52:23.576Z'
  content: '2027-01-01T00:57:13.642Z'
labels:
  - docs
milestone: m-0
dependencies: []
modified_files:
  - README.md
  - docs/user
  - src
  - tests/cli.rs
priority: medium
type: enhancement
ordinal: 7000
workflow_history:
  - at: '2027-01-01T00:51:05Z'
    status: In Progress
  - at: '2027-01-01T00:52:23Z'
    from: In Progress
    status: Done
    checked: {ac: [1, 2]}
  - at: '2027-01-01T00:57:13Z'
    checked: {ac: [2]}
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
The page of `reel browser` says video files while the commands and the handbook say films. Collections also hold home videos, lectures and series, so the wider word fits. `verify::VERSION` and the sidecar format stay as they are.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [x] #1 Output, help, handbook and README say video file
- [x] #2 The sidecar key `film` is `file`, and `--json` says `file` and `files`; the format version stays 1 and old sidecars are not read, as the user decided: nobody else uses reel yet
<!-- AC:END -->

## Final Summary

<!-- SECTION:FINAL_SUMMARY:BEGIN -->
Texts, help, handbook and README say video file, example paths /srv/videos and video.mp4. The keys are file and files. Sidecars written before are converted once outside the repository.
<!-- SECTION:FINAL_SUMMARY:END -->
