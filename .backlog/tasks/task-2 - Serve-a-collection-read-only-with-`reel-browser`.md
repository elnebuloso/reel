---
id: TASK-2
title: Serve a collection read-only with `reel browser`
status: Done
assignee: []
created_date: '2027-01-01T00:07:20Z'
updated_date: '2027-01-01T00:10:56Z'
field_updated_at:
  status: '2027-01-01T00:10:56.532Z'
  content: '2027-01-01T00:10:56.532Z'
labels:
  - browser
milestone: m-0
dependencies:
  - TASK-1
modified_files:
  - src/browser.rs
  - src/cli.rs
  - src/main.rs
  - src/run.rs
  - src/review.rs
  - src/show.rs
priority: high
type: feature
ordinal: 2000
workflow_history:
  - at: '2027-01-01T00:07:21Z'
    status: To Do
  - at: '2027-01-01T00:10:20Z'
    from: To Do
    status: In Progress
  - at: '2027-01-01T00:10:56Z'
    from: In Progress
    status: Done
    checked: {ac: [1, 2, 3, 4, 5, 6]}
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
A collection often lies on a machine without a desktop, and its films are private. The server therefore needs no extra software, listens locally unless told otherwise and cannot change anything. `verify::VERSION` and the sidecar format stay as they are: no check finds more than before.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [x] #1 `reel browser [PATH]` serves on 127.0.0.1:7335 and prints the address; `--port` and `--host` change it
- [x] #2 A busy port leads to the offer of the next free one on a terminal, and to exit 2 naming it without one
- [x] #3 A host other than loopback is warned about
- [x] #4 Only GET is answered, a foreign Host header is refused on loopback, and only films the walk found can be asked for
- [x] #5 No request writes into the collection or touches the lock of a run
- [x] #6 Ctrl-C ends the command with exit 0
<!-- AC:END -->

## Final Summary

<!-- SECTION:FINAL_SUMMARY:BEGIN -->
reel browser serves on std::net without a new dependency. Covered by unit tests in src/browser.rs and by tests/cli.rs; the question for a busy port was tried by hand on a terminal. A run is recognised by its lock file and /proc, without trying the lock.
<!-- SECTION:FINAL_SUMMARY:END -->
