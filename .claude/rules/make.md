# Project commands

The `Makefile` provides the commands for working here; `make help` prints the list.

- **Use the target, not the command behind it.** Where bypassing one seems necessary, the target is
  wrong or missing: say which.
- **A command you need twice becomes a target.** A recipe of a few lines stays in the `Makefile`; once
  it branches, loops or carries logic worth reading on its own, it moves to `scripts/`.
- **A new target is documented and phony.** It carries a `## ` description, the line `make help` prints,
  and goes into `.PHONY` unless it really produces the file it is named after.
