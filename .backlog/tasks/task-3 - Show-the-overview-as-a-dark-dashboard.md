---
id: TASK-3
title: Show the overview as a dark dashboard
status: To Do
assignee: []
created_date: '2027-01-01T00:07:21Z'
labels:
  - browser
milestone: m-0
dependencies:
  - TASK-2
priority: high
type: feature
ordinal: 3000
workflow_history:
  - at: '2027-01-01T00:07:23Z'
    status: To Do
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
A list of counts does not show where in the collection a damage sits. One frame per film makes the whole collection visible at once. `verify::VERSION` and the sidecar format stay as they are: no check finds more than before.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [ ] #1 The page says in one sentence how the collection stands and offers the next command to copy
- [ ] #2 A contact sheet shows every film as one frame in the colour of its state, usable with 10,000 films
- [ ] #3 Films that need a person, what is due and the age of the last checks are shown
- [ ] #4 The page loads nothing from the network, works at phone width and by keyboard
- [ ] #5 An empty collection, one never checked and a failed request each have their own message
<!-- AC:END -->
