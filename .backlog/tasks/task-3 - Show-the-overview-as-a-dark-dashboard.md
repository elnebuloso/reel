---
id: TASK-3
title: Show the overview as a dark dashboard
status: Done
assignee: []
created_date: '2027-01-01T00:07:21Z'
updated_date: '2027-01-01T00:42:41Z'
field_updated_at:
  status: '2027-01-01T00:15:14.057Z'
  content: '2027-01-01T00:42:41.877Z'
labels:
  - browser
milestone: m-0
dependencies:
  - TASK-2
modified_files:
  - src/browser.rs
  - src/browser/index.html
  - src/browser/style.css
  - src/browser/app.js
priority: high
type: feature
ordinal: 3000
workflow_history:
  - at: '2027-01-01T00:07:23Z'
    status: To Do
  - at: '2027-01-01T00:12:46Z'
    from: To Do
    status: In Progress
  - at: '2027-01-01T00:15:14Z'
    from: In Progress
    status: Done
    checked: {ac: [1, 2, 3, 4, 5]}
  - at: '2027-01-01T00:42:41Z'
    checked: {ac: [1, 2, 3, 4]}
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
A list of counts does not show where in the collection a damage sits. One frame per film makes the whole collection visible at once. `verify::VERSION` and the sidecar format stay as they are: no check finds more than before.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [x] #1 The overview fills the window; only its parts scroll, never the page, except on a narrow screen
- [x] #2 A ring shows the states of all video files and the age of their last checks, the counts beside it; small slices stay visible
- [x] #3 Reading the collection shows how many of how many video files are read
- [x] #4 Findings, past runs, the next command to copy and what is due are on the overview
- [x] #5 The page loads nothing from the network, works at phone width and by keyboard
- [x] #6 An empty collection, one never checked and a failed request each have their own message
<!-- AC:END -->

## Implementation Notes

<!-- SECTION:NOTES:BEGIN -->
The contact sheet of the first version gave way to a ring and a console layout after the user saw it; the page says video files, the rest of reel still says films.
<!-- SECTION:NOTES:END -->

## Final Summary

<!-- SECTION:FINAL_SUMMARY:BEGIN -->
One page without a build step: the standing in a sentence, the next command, a canvas with one frame per film, findings, ages and what is due. Looked at in Chrome with 0, 1, 640 and 10,000 films, at desktop and phone width; no request leaves the server, no console errors.
<!-- SECTION:FINAL_SUMMARY:END -->
