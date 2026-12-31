# Tests

- **New code gets tests where the logic can fail**: branches, edge cases, error paths. No test for a
  getter, a pass-through or a constant. Logic goes into unit tests beside the code, the behaviour of a
  command into `tests/cli.rs`.
- **Bugfixes need a regression test** that fails before the fix and passes after it. Not sensibly
  testable? Say why.
- **A test fails only when the code is broken.** Nothing in a test depends on the current time, a
  random value, the order tests run in, the number of cores, or the machine's timezone, locale or
  network.
- **Tests pass as root, too.** Root writes through a read-only folder, so no test relies on file
  permissions to make a write fail; stage the failure another way.
- **Every test gets its own scratch folder.** Tests run in parallel; two that build the same path from
  the same inputs overwrite each other's file and fail now and then. Make the name unique per call, not
  per input.
- **A hardlink is the same file.** `make bench` hardlinks the films of `.tmp/bbb/` into its work folder;
  whatever writes into one writes into all of them. A test or measurement that changes an original
  (chapters or repair in place, undo) works on a real copy, never on a hardlink or on a film in
  `.tmp/bbb/` itself.
- **What only happens on a network share is tested by hand on one**, in a folder of its own and never on
  films somebody needs. Wait 2–3 seconds between writing a film and judging it: until the server has
  closed the file, a folder listing can still give its old mtime.
