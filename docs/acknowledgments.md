# Acknowledgments

## Design references

- [Waymux](https://gitlab.com/tek.cat/waymux) provided a comparison for headless sessions and recording.
- [Offstage](https://github.com/thesepehrm/offstage) inspired text observations and checks inside batches.
- [Cua](https://github.com/trycua/cua) helped frame the goal of background computer use.

## Building blocks

Wayroom uses [Smithay](https://github.com/Smithay/smithay) for Wayland composition and XWayland integration, [AT-SPI](https://gitlab.gnome.org/GNOME/at-spi2-core) for accessibility and [FFmpeg](https://ffmpeg.org/) for recording. See Cargo.lock for pinned Rust dependencies. Each dependency retains its own license.

## Rust dependency notices

[Bundled notices](../LICENSES/Rust-dependencies.txt) are generated from the Cargo graph for Linux x86-64 and ARM64. After updating dependencies, run `cargo deny --config tools/licenses/deny.toml check licenses` and regenerate with `cargo about generate --config tools/licenses/about.toml tools/licenses/about.hbs | python3 -c 'import sys; print("\n".join(s.rstrip() for s in sys.stdin).rstrip())' > LICENSES/Rust-dependencies.txt`. Review the changes before packaging. The list covers Rust dependencies. External programs installed by the operating system have their own licensing and packaging.
