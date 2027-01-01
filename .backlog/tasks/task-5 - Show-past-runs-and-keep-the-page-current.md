---
id: TASK-5
title: Show past runs and keep the page current
status: To Do
assignee: []
created_date: '2027-01-01T00:07:25Z'
labels:
  - browser
milestone: m-0
dependencies:
  - TASK-4
priority: medium
type: feature
ordinal: 5000
workflow_history:
  - at: '2027-01-01T00:07:27Z'
    status: To Do
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
Every run leaves a report in `.reel/reports/`, which nothing shows; a nightly run that stopped running goes unnoticed. `verify::VERSION` and the sidecar format stay as they are: no check finds more than before.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [ ] #1 The last 30 runs are listed with start, duration, result and what they did
- [ ] #2 A broken report is skipped and does not hide the others
- [ ] #3 A run in progress on this machine is shown
- [ ] #4 The page refreshes itself every 60 s, every 10 s during a run, and only while it is visible
<!-- AC:END -->
