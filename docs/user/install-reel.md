# How to install or update reel

This is how you install the latest release of reel. The same command updates an installed reel.

reel needs no other programs to run, not even `ffmpeg`.

## Install the latest release

You need Linux on x86_64 (amd64), whatever the distribution, and `curl`:

```bash
curl -fsSL https://github.com/elnebuloso/reel/releases/latest/download/install.sh | bash
```

The script checks the download against its checksum and puts it in place as `/usr/local/bin/reel`. It
asks for `sudo` only if you may not write there. Check that your shell finds reel:

```bash
reel --version
```

**Into another folder**, for example without `sudo` into your own (it has to be in your `PATH`):

```bash
curl -fsSL https://github.com/elnebuloso/reel/releases/latest/download/install.sh | REEL_INSTALL_DIR=~/.local/bin bash
```

**A certain version:**

```bash
curl -fsSL https://github.com/elnebuloso/reel/releases/latest/download/install.sh | bash -s -- v0.1.0
```

The [releases](https://github.com/elnebuloso/reel/releases) also hold the binary by itself, its checksum
and the licenses of all it contains.

## Build it yourself

You need `make` and a Rust toolchain from [rustup](https://rustup.rs/), which fetches the version named in
`rust-toolchain.toml`. In the folder with reel's source:

```bash
make build
sudo install -m 755 target/release/reel /usr/local/bin/reel
```

`make dist` builds the binary the releases ship, linked statically so that it runs on any Linux on x86_64.
It is then `dist/reel-x86_64-linux`.

## Update and remove

To update, run the install command again. A reel that is running at that moment, for example
from a timer, finishes with its old file; the next start takes the new one. If the new version finds more
than the old one, `reel run` checks the video files again
([why](check-levels.md#when-a-video-file-is-due-again)).

To remove reel, delete the binary: `sudo rm /usr/local/bin/reel`. The sidecars and `.reel/` in your
collection stay.

Next: [How to check a folder of new video files](check-new-video-files.md) or
[How to have reel check every night](check-every-night.md).
