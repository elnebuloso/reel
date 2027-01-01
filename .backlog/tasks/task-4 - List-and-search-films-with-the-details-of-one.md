---
id: TASK-4
title: List and search films, with the details of one
status: To Do
assignee: []
created_date: '2027-01-01T00:07:23Z'
labels:
  - browser
milestone: m-0
dependencies:
  - TASK-3
priority: medium
type: feature
ordinal: 4000
workflow_history:
  - at: '2027-01-01T00:07:25Z'
    status: To Do
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
Today the sidecar of a film is readable only one by one with `reel show`. `verify::VERSION` and the sidecar format stay as they are: no check finds more than before.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [ ] #1 Every film is listed with state, last check and size, searchable by name and filterable by state
- [ ] #2 Choosing a film shows what `reel show --no-check` tells about it
- [ ] #3 Filter and chosen film are in the address, so back and bookmarks work
<!-- AC:END -->
