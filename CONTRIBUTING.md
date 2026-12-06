# Contributing to `claudectl`

Thank you for contributing to `claudectl`. Before opening a pull request, read [GLOSSARY.md](GLOSSARY.md) for canonical domain terminology and [AGENTS.md](AGENTS.md) for credential and Keychain invariants.

## Prerequisites

- Rust `1.89+` (edition 2024)
- Optional for PostgreSQL HA server tests: local PostgreSQL 16 (`CLAUDECTL_TEST_DATABASE_URL`)
- Optional for linting: [Trunk CLI](https://docs.trunk.io/cli) (`trunk check`)
- Optional for re-rendering the demo video: Node.js `20+`, `pnpm`, and `ffmpeg`

## Local Verification

Run the Rust checks before opening a pull request:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets
cargo clippy --all-targets --all-features
cargo test --all-targets
cargo test --all-targets --features server
```

When Trunk is installed locally, run `trunk check` to catch formatting, YAML, or advisory issues before CI runs.

## Design Invariants

Keep these core invariants intact when modifying credentials, switching, or server sessions:

1. **Active profile refresh ownership.** Never auto-refresh the active local profile; Claude Code owns its refresh token.
2. **Offline local switching.** Explicit local `use` and `switch` must not contact Anthropic.
3. **macOS Keychain safety.** Run the Keychain unlock preflight before writing live credentials (and before opening the browser during `login`). Never accept, pass, store, or log a Keychain password.
4. **Extra-usage protection.** Automatic selection (`use`, `run`, failover) must exclude accounts with extra usage enabled or unknown billing status and accounts with 5% or less weekly headroom.
5. **No secret leakage.** Never log raw OAuth tokens, refresh grants, or service-account bearer credentials. Tests must use isolated temporary directories.

## Re-rendering the Demo Video and Social Preview

The README GIF, 1080p MP4 walkthrough, and 1280x640 GitHub social preview are built programmatically with [Remotion](https://www.remotion.dev/) in [`demo-video/`](demo-video/):

```sh
cd demo-video
pnpm install
pnpm run render:all
ffmpeg -y -i ../docs/assets/claudectl-demo.mp4 \
  -vf "fps=12,scale=960:-1:flags=lanczos,split[s0][s1];[s0]palettegen=max_colors=128:stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=3" \
  ../docs/assets/claudectl-demo.gif
```

## Pull Requests

- Use the pull request template (`Summary`, `Evidence`, `Merge Danger`).
- Keep commits focused and reference any related issues.
- Report security issues privately through [SECURITY.md](SECURITY.md) rather than a public pull request or issue.
