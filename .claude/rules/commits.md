# Commits

- **Conventional Commits, one coherent change per commit.** Don't bundle unrelated work.
  Example: `fix(check): name the track a finding belongs to`
- **Every commit has a scope.** It names the part of the project the change touches, in the words the
  history already uses. A change across several parts takes the one it is about.
- **Pick the type for what the user of reel gets.** `feat` and `fix` only for behaviour that ships;
  `chore`, `docs`, `ci`, `test` and `refactor` for everything else. A fix to something not released yet
  belongs to its feature and is no `fix` of its own.
- **Rebase, don't merge.** Never force-push or amend what is on `main`.
