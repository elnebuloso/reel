# How to install or update reel

This is how you build reel from its source and put it in place. The same steps update an installed
reel.

## What you need

- Linux.
- `make` and a Rust toolchain with `cargo`, for example from [rustup](https://rustup.rs/). reel is
  tested with Rust 1.99.
- `sudo` rights if reel is to go into `/usr/local/bin`.

reel needs no other programs to run, not even `ffmpeg`.

## Install

1. Build the binary in the folder with reel's source:

   ```bash
   make build
   ```

2. Put it in place:

   ```bash
   sudo install -m 755 target/release/reel /usr/local/bin/reel
   ```

   Without `sudo`, into your own folder (it has to be in your `PATH`):

   ```bash
   install -D -m 755 target/release/reel ~/.local/bin/reel
   ```

3. Check that your shell finds it:

   ```bash
   reel --version
   ```

## Build one binary for several machines

`make dist` builds a statically linked binary that runs on any Linux on amd64 (`x86_64`), whatever its
distribution. It needs the musl target of Rust:

```bash
rustup target add x86_64-unknown-linux-musl
make dist
```

The binary is then `dist/reel-x86_64-linux`, with its checksum and the licenses of all it
contains beside it. Copy it to the other machine and put it in place there as in step 2.

## Update and remove

To update, fetch the new source and repeat the steps. A reel that is running at that moment, for example
from a timer, finishes with its old file; the next start takes the new one. If the new version finds more
than the old one, `reel run` checks the films again
([why](check-levels.md#when-a-film-is-due-again)).

To remove reel, delete the binary: `sudo rm /usr/local/bin/reel`. The sidecars and `.reel/` in your
collection stay.

Next: [How to check a folder of new films](check-new-films.md) or
[How to have reel check every night](check-every-night.md).
