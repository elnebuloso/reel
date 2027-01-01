---
id: TASK-4
title: List and search films, with the details of one
status: Done
assignee: []
created_date: '2027-01-01T00:07:23Z'
updated_date: '2027-01-01T00:42:42Z'
field_updated_at:
  content: '2027-01-01T00:42:42.086Z'
  status: '2027-01-01T00:42:42.086Z'
labels:
  - browser
milestone: m-0
dependencies:
  - TASK-3
modified_files:
  - src/browser.rs
  - src/browser/app.js
priority: medium
type: feature
ordinal: 4000
workflow_history:
  - at: '2027-01-01T00:07:25Z'
    status: To Do
  - at: '2027-01-01T00:42:42Z'
    from: To Do
    status: Done
    checked: {ac: [1, 2, 3, 4]}
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
Today the sidecar of a film is readable only one by one with `reel show`. `verify::VERSION` and the sidecar format stay as they are: no check finds more than before.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [x] #1 Every video file is listed with its full folder, state, last check and size, searchable by folder and name
- [x] #2 Facets for state, last check and type can be combined and count what they would show
- [x] #3 Choosing a file opens a drawer over the list with what its sidecar holds, laid out for a person
- [x] #4 Filters and chosen file are in the address, so back and bookmarks work
<!-- AC:END -->

## Final Summary

<!-- SECTION:FINAL_SUMMARY:BEGIN -->
List with facets and a drawer fed by the sidecar, without the bytes undo writes back. No facet for folders: a collection can have more than a thousand, the search covers them.
<!-- SECTION:FINAL_SUMMARY:END -->
