# Contributing

Issues and pull requests are welcome. This file is the setup and the exact
commands; the [README](README.md) says what Gyro does.

## Setup

| Path | What it is |
|------|------------|
| `src/main.rs` | the window (egui on OpenGL), the view and the command line (`--check`, `--thumbnail`) |
| `src/load.rs` | the file readers: every format becomes one triangle mesh; SolidCraft and Blender for the formats they convert |
| `src/render.rs` | the CPU renderer for thumbnails (the file manager's sandbox has no GPU) |
| `packaging/` | install script, menu entry, icon, MIME types, thumbnailer |

Needs a Rust toolchain (edition 2024, Rust 1.95 or newer, for egui) and a C++ compiler (the meshoptimizer decoder is built from source).
`solidcraft-cli` and `blender` are only needed to open the formats they convert.

## Before you open a pull request

CI runs both on every pull request; run them first and make sure both pass:

```sh
cargo clippy --all-targets -- -D warnings
cargo test
```

## Conventions

- **GitHub Actions are pinned to a full commit SHA** with the version in a
  comment; Dependabot proposes updates.
- **Releases:** push a tag `vX.Y.Z` that matches `Cargo.toml`; the release workflow
  builds the Linux tarball on Ubuntu 22.04 and attaches it with `SHA256SUMS.txt`.
  Run `python3 packaging/third-party-notices.py` after a dependency change to see the notices.

## Issues and pull requests

Open an issue first for anything beyond a typo, saying what you want and why.
Work on a branch named `<issue number>-short-name`, and start the pull request
description with `Closes #<number>`. Run the checks above; the maintainer
merges with a rebase (linear history).
