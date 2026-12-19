# Waterfall

- Use `nix develop` on Linux. Run `cargo fmt --all --check`, `cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked --all-targets`.
- Install with `nix profile install .`. For a local Cargo install, run `cargo install --locked --path . --root ~/.local` and `cp -r packaging/share ~/.local/`.
- Generate the gettext template with `nix build .#pot -o po/waterfall.pot`. `nix flake check` verifies the catalogs.
- Keep GTK on the main thread. Route UI events through Relm4 and keep X11 and Wayland details in their respective backends.
- Read process settings only in `src/environment.rs`. Initialize the snapshot before starting threads and keep live device checks separate.
- Keep tests offline and isolated from host input, microphones and credentials. Never commit tokens, traces or recordings.
