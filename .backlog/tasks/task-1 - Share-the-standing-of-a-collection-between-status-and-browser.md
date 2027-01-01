---
id: TASK-1
title: Share the standing of a collection between status and browser
status: Done
assignee: []
created_date: '2027-01-01T00:07:18Z'
updated_date: '2027-01-01T00:10:20Z'
field_updated_at:
  status: '2027-01-01T00:10:20.441Z'
  content: '2027-01-01T00:10:20.441Z'
labels:
  - status
milestone: m-0
dependencies: []
modified_files:
  - src/status.rs
  - src/run.rs
priority: high
type: chore
ordinal: 1000
workflow_history:
  - at: '2027-01-01T00:07:20Z'
    status: To Do
  - at: '2027-01-01T00:08:14Z'
    from: To Do
    status: In Progress
  - at: '2027-01-01T00:10:20Z'
    from: In Progress
    status: Done
    checked: {ac: [1, 2, 3, 4]}
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
The browser has to show the same numbers as `reel status`. Counting them in a second place would let the two drift apart. `verify::VERSION` and the sidecar format stay as they are: no check finds more than before.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [x] #1 One function walks the collection and returns tally, summary and the state of every film
- [x] #2 The state of a film carries the label of the summary row it is counted in
- [x] #3 The output of `reel status` and `reel status --json` is unchanged
- [x] #4 The report of a run says when the run ended
<!-- AC:END -->

## Final Summary

<!-- SECTION:FINAL_SUMMARY:BEGIN -->
status::standing walks the collection once and gives tally, summary and every film with its state; the report of a run has an `ended` field. The existing status tests pass unchanged.
<!-- SECTION:FINAL_SUMMARY:END -->
