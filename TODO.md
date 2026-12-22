# Aura UI progression

## Lot 1 — Conversation layout
- [x] Implement and publish the compact conversation rendering.
- [x] Run remote validation and provide preview binaries.

## Lot 2 — Sidebar and frameless panels
- [x] Implement one `Spaces` and one `Rooms` heading without changing room order or selection.
- [x] Thin the frameless separator and remove the duplicate room title.
- [x] Commit and push to `ui-neovim` (`02c951e`).
- [x] Pass focused GitHub Actions tests and release build: [run 51189887756](https://github.com/Nawal-alao/aura/actions/runs/51189887756).
- [x] Download the artifact and replace `aura`, `aura-daemon`, and `aura-tui` in `~/.cargo/bin`; verified the installed binaries against the artifact hashes.
- [x] Receive visual approval for the new rendering.

## Notes
- No local compilation; builds and tests run through GitHub Actions.
- A full `cargo test -p aura-matrix-tui` attempt reported 460 passing and 11 failures in composer, help, and search tests, outside the files changed for Lot 2. The workflow currently runs the focused rendering regressions.
