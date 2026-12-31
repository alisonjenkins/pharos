# ADR-0174: Native Linux builds link with mold

- **Status:** Accepted
- **Date:** 2026-12-31T08:00:00Z
- **Deciders:** Alison (asked for the move on 2026-12-31)

## Context

Pharos's binaries are large: the debug `pharos` server binary is about
510 MB, and a workspace test run links well over a hundred test binaries.
Every edit-build-test loop and every CI check pays for those links again.

`.cargo/config.toml` already chose a faster linker than GNU ld for the
`x86_64-unknown-linux-gnu` target, `-C link-arg=-fuse-ld=lld`, with `pkgs.lld`
in the devShell. That choice had no ADR; its rationale, faster links, is in the
file's comment. Two things had moved on since:

- Since Rust 1.90 rustc links this target with its own bundled `rust-lld` by
  default, so the flag no longer changed anything. The nix sandbox builds
  (crane, the UI bundle) never had `ld.lld` on PATH and linked through the
  bundled one.
- mold is a newer linker built for speed. On a cloud container, relinking the
  debug server binary after a one-line change to `main.rs` (cargo's own time,
  so it includes recompiling that one crate) took 3.3 to 3.7 s with rust-lld
  and 2.3 to 2.6 s with mold 2.42.

The flag in `.cargo/config.toml` reaches every build of this target's
binaries inside the repository, with or without an explicit
`--target x86_64-unknown-linux-gnu`. A build for another target passes
`--target`, and cargo then leaves `[target.<host>]` rustflags off its build
scripts and proc macros (checked with cargo 1.101.0), so the wasm UI bundle
and the Android apps do not need mold. `kobo/build.sh` does: it builds inside the repository with Cobalt's
Rust 1.85.1, and its `cargo test`, `cargo clippy` and `kobo-cli` build run
natively.

## Decision

We will link the native Linux target with mold:

- `.cargo/config.toml`: `[target.x86_64-unknown-linux-gnu] rustflags =
  ["-C", "link-arg=-fuse-ld=mold"]`. The link-arg comes after the
  `-fuse-ld=lld` rustc adds itself, so the cc driver runs `ld.mold`. We do not
  also pass `-C linker-features=-lld`: Rust 1.85 rejects it, which would break
  `kobo/build.sh`.
- `pkgs.mold` (nixpkgs' wrapped mold, which adds the store rpaths like the
  rest of the cc toolchain) replaces `pkgs.lld` in the devShell, and joins the
  inputs of every nix build that compiles this workspace with cargo: the
  crane builds through `pharosCommonArgs` (binaries, tests, doctests, clippy,
  the aligner), `pharosUiBundle`, and the Android shell.
- `kobo/build.sh` checks for `ld.mold` and its README installs `nixpkgs#mold`.

wasm keeps wasm-ld, and the Android and Kobo targets keep their toolchains'
linkers; only links for the build machine change.

## Consequences

- Faster relinks everywhere the native target links: local dev, `just test*`,
  and the nix checks CI runs.
- A build outside the devShell or nix now needs mold installed. Without it gcc
  stops with `cannot find 'ld'`. The same was already true of lld for anyone
  building on a toolchain older than 1.90.
- Other targets (aarch64 Linux, macOS) are untouched and link with their
  defaults.
- Reversing this is one line in `.cargo/config.toml` plus the input lists.

## Alternatives considered

- **Keep rustc's bundled rust-lld** (what actually ran): nothing to install,
  but slower, and Alison asked for mold.
- **`linker = "clang"` with `-fuse-ld=mold`**: needs clang on PATH as well,
  for no gain over the cc driver, which handles `-fuse-ld=mold` since gcc 12.1.
- **The unwrapped `mold` binary in nix**: links, but skips the nix ld-wrapper,
  so binaries miss the store rpaths the wrapped linker adds.

## References

- `.cargo/config.toml`, `flake.nix` (`pharosCommonArgs`, `pharosUiBundle`,
  `devShells.default`, `legacyPackages.android`), `kobo/build.sh`.
- Rust 1.90 release notes: rust-lld as the default linker on
  `x86_64-unknown-linux-gnu`.
