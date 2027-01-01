---
id: TASK-2
title: Serve a collection read-only with `reel browser`
status: To Do
assignee: []
created_date: '2027-01-01T00:07:20Z'
labels:
  - browser
milestone: m-0
dependencies:
  - TASK-1
priority: high
type: feature
ordinal: 2000
workflow_history:
  - at: '2027-01-01T00:07:21Z'
    status: To Do
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
A collection often lies on a machine without a desktop, and its films are private. The server therefore needs no extra software, listens locally unless told otherwise and cannot change anything. `verify::VERSION` and the sidecar format stay as they are: no check finds more than before.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [ ] #1 `reel browser [PATH]` serves on 127.0.0.1:7335 and prints the address; `--port` and `--host` change it
- [ ] #2 A busy port leads to the offer of the next free one on a terminal, and to exit 2 naming it without one
- [ ] #3 A host other than loopback is warned about
- [ ] #4 Only GET is answered, a foreign Host header is refused on loopback, and only films the walk found can be asked for
- [ ] #5 No request writes into the collection or touches the lock of a run
- [ ] #6 Ctrl-C ends the command with exit 0
<!-- AC:END -->
