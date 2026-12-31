# Code

- **Simplicity first.** Minimum code that solves the problem: no speculative features, no error
  handling for impossible cases. An abstraction or a dependency needs a second implementation or a
  test that cannot do without it.
- **Surgical changes.** Touch only what the change requires. Match the existing style, don't refactor
  what isn't broken, remove what your change leaves unused.
- **Evidence over estimate.** A claim about how ffmpeg, a standard, a library or a platform behaves, or
  a quantity, names its evidence (documentation, source code or a measurement) or is marked a guess.
- **Write for a human maintainer.** Known patterns over invented ones, plain constructs over language
  tricks.
- **Everything in source is English**: identifiers, comments, commits, logs, test descriptions, script
  output.
- **Default to no comment.** Comment only a *why* the code can't show (constraint, workaround,
  trade-off), and state it there instead of pointing to a ticket. Doc comments say only what the
  signature doesn't.
