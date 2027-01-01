---
id: TASK-5
title: Show past runs and keep the page current
status: Done
assignee: []
created_date: '2027-01-01T00:07:25Z'
updated_date: '2027-01-01T00:42:35Z'
field_updated_at:
  status: '2027-01-01T00:42:35.369Z'
  content: '2027-01-01T00:42:35.369Z'
labels:
  - browser
milestone: m-0
dependencies:
  - TASK-4
modified_files:
  - src/browser/app.js
  - src/run.rs
priority: medium
type: feature
ordinal: 5000
workflow_history:
  - at: '2027-01-01T00:07:27Z'
    status: To Do
  - at: '2027-01-01T00:42:35Z'
    from: To Do
    status: Done
    checked: {ac: [1, 2, 3, 4]}
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
Every run leaves a report in `.reel/reports/`, which nothing shows; a nightly run that stopped running goes unnoticed. `verify::VERSION` and the sidecar format stay as they are: no check finds more than before.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [x] #1 The last 30 runs are listed with start, duration, result and what they did
- [x] #2 A broken report is skipped and does not hide the others
- [x] #3 A run in progress on this machine is shown
- [x] #4 The page refreshes itself every 60 s, every 10 s during a run, and only while it is visible
<!-- AC:END -->

## Final Summary

<!-- SECTION:FINAL_SUMMARY:BEGIN -->
Runs come from .reel/reports, a broken one is skipped. A real reel run was shown while it worked and gone after it. Refreshes every 60 s, 10 s during a run, only while visible.
<!-- SECTION:FINAL_SUMMARY:END -->
