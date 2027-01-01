---
id: TASK-1
title: Share the standing of a collection between status and browser
status: To Do
assignee: []
created_date: '2027-01-01T00:07:18Z'
labels:
  - status
milestone: m-0
dependencies: []
priority: high
type: chore
ordinal: 1000
workflow_history:
  - at: '2027-01-01T00:07:20Z'
    status: To Do
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
The browser has to show the same numbers as `reel status`. Counting them in a second place would let the two drift apart. `verify::VERSION` and the sidecar format stay as they are: no check finds more than before.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [ ] #1 One function walks the collection and returns tally, summary and the state of every film
- [ ] #2 The state of a film carries the label of the summary row it is counted in
- [ ] #3 The output of `reel status` and `reel status --json` is unchanged
- [ ] #4 The report of a run says when the run ended
<!-- AC:END -->
