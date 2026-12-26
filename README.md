<div align="center">

# claudectl

**Multi-account manager, weekly capacity selector, and resilient session launcher for Anthropic Claude Code.**

[![CI](https://github.com/Sawmills/claudectl/actions/workflows/ci.yml/badge.svg)](https://github.com/Sawmills/claudectl/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Sawmills/claudectl?label=release)](https://github.com/Sawmills/claudectl/releases/latest)
[![Rust](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux-lightgrey.svg)](https://github.com/Sawmills/claudectl/releases/latest)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

Run multiple Claude Code accounts across enrolled laptops, CI jobs, and local profiles without leaking refresh tokens, hitting accidental extra-usage charges, or losing your `~/.claude` setup.

[Install](#install) · [Quick Start](#quick-start) · [Workflows](#workflows) · [How It Works](#how-it-works) · [Commands](#command-reference) · [Docs](#documentation) · [Contributing](#contributing--security)

<br />

<a href="docs/assets/claudectl-demo.mp4">
  <img src="docs/assets/claudectl-demo.gif" alt="claudectl animated walkthrough showing usage status, plain claude PATH shim with failover, limit resets, and PostgreSQL HA account server" width="880" />
</a>

<sub>
  <a href="docs/assets/claudectl-demo.mp4">Watch 1080p MP4 (25s)</a> ·
  <a href="docs/assets/social-preview.png">Social preview banner</a> ·
  <a href="demo-video/">Remotion source</a>
</sub>

</div>

---

```text
❯ claudectl status
┌──────────┬──────┬─────────┬───────────┬──────────────────────────┬────────┬───────────┬───────────┐
│ Account  ┆ Plan ┆ 5h used ┆ 7d weekly ┆ Window resets            ┆ Offers ┆ Pace      ┆ State     │
╞══════════╪══════╪═════════╪═══════════╪══════════════════════════╪════════╪═══════════╪═══════════╡
│ * work   ┆ Max  ┆ 18%     ┆ 34%       ┆ in 2d 06h (Mon Dec 07)   ┆ 1      ┆ -6 behind ┆ on server │
│ personal ┆ Pro  ┆ 6%      ┆ 14%       ┆ in 4d 18h (Thu Dec 10)   ┆ 0      ┆ -11 behind┆ on server │
│ ci-pool  ┆ Max  ┆ 84%     ┆ 79%       ┆ in 1d 12h (Sun Dec 06)   ┆ 2      ┆ +18 ahead ┆ on server │
└──────────┴──────┴─────────┴───────────┴──────────────────────────┴────────┴───────────┴───────────┘
Next: claudectl run work

❯ claudectl use && claude
✔ Default server account set to work (~/.local/claudectl/bin/claude active on PATH)
```

## Why `claudectl`

- **Drain the earliest weekly reset first.** Automatic `use` and `run` pick an eligible account below 80% five-hour use whose weekly window resets earliest, keeping included capacity from going unused.
- **Keep refresh credentials off laptops.** The `claudectl-server` account server holds AES-GCM encrypted refresh grants in PostgreSQL HA or file storage; enrolled machines receive access tokens only.
- **No accidental extra-usage bills.** Automatic selection excludes accounts with 5% or less weekly headroom, accounts with extra usage enabled, and any account whose billing state is unknown.
- **Plain `claude`, intact `~/.claude`.** A lightweight PATH shim routes plain `claude` through your default server account while preserving your local conversations, skills, hooks, memory, and folder trust byte-for-byte.
- **Session recovery.** After an authentication failure, an idle session can resume on the same account with a fresh token even after recent typing or a cron fire. Explicit `claudectl hold` locks protect every restart. The resumed session keeps its last assistant `/model` ID.

## Operating Modes

Both modes share the same CLI and can coexist on one machine.

| Capability              | Account Server (`claudectl-server`)                                | Local Profiles (Single Machine)                                     |
| ----------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------- |
| Credential storage      | Encrypted server vault; refresh grants stay off machines           | `~/.claudectl/profiles/<alias>/` plus macOS Keychain                |
| Sign-in & login renewal | Company SSO (`claudectl server connect`) + `add` / `renew`         | Standalone OAuth (`claudectl login`) or `claudectl save`            |
| Plain `claude` routing  | PATH shim (`claudectl use` / `claudectl shim install`)             | Local offline Keychain + credentials swap (zero network calls)      |
| Session supervision     | Supervised `claudectl run` with bounded renewal, failover & `hold` | Isolated `claudectl claude --lane` and `claudectl exec --profile`   |
| Unattended jobs         | Shared service credential (`CLAUDECTL_SERVICE_TOKEN`)              | Pinned `exec --profile` with `--expect-account` & `--expect-sha256` |
| Administration          | Web dashboard (`/accounts`), `devices`, instant `revoke`           | Local Keychain unlock preflight via `security(1)`                   |

---

## Install

Install [Claude Code](https://code.claude.com/docs/en/setup) first, then install `claudectl`:

### Homebrew (macOS & Linux)

```sh
brew install Sawmills/tap/claudectl
# Upgrade later:
brew upgrade claudectl
```

### Cargo (from source)

Requires Rust `1.89+`:

```sh
cargo install --git https://github.com/Sawmills/claudectl --locked
```

To build the optional account server binary (`claudectl-server`):

```sh
cargo install --git https://github.com/Sawmills/claudectl --locked --features server --bin claudectl-server
```

### Prebuilt Binaries

Download release archives for macOS and Linux from the [latest GitHub Release](https://github.com/Sawmills/claudectl/releases/latest).

<details>
<summary>Shell completions (zsh, bash, fish)</summary>

```sh
# zsh (source after compinit)
source <(claudectl completions zsh)

# bash
mkdir -p ~/.local/share/bash-completion/completions && claudectl completions bash > ~/.local/share/bash-completion/completions/claudectl

# fish
mkdir -p ~/.config/fish/completions && claudectl completions fish > ~/.config/fish/completions/claudectl.fish
```

</details>

---

## Quick Start

### Team Account Server

Use the HTTPS account server URL supplied by your operator. Connect once per machine with company SSO, select an eligible account, and start Claude Code:

```sh
claudectl server connect https://accounts.example.com --name laptop
claudectl status
claudectl use
claude
```

`claudectl use` selects the default server account for new plain `claude` launches, installs or updates the PATH shim, and prints one `PATH` export line if your shell does not put `~/.local/claudectl/bin` first. Run that printed export command before launching `claude`; `claudectl` never modifies shell startup files, and running sessions keep their existing account.

### Local Profiles (Single Machine, Without a Server Connection)

On a machine not connected to an account server (when connected, bare `claudectl use` selects a server account):

```sh
claudectl save work            # Save the currently signed-in Claude Code account
claudectl login personal       # Sign in via OAuth, save, and activate a second profile
claudectl status               # Inspect 5-hour, weekly, and model limits across profiles
claudectl use                  # Auto-select the eligible local profile with the earliest weekly reset
```

---

## Workflows

### Choose an Account, Resume, and Fail Over

```sh
claudectl use work                     # Set default server account for plain `claude`
claudectl run work                     # Launch Claude Code directly on `work`
claudectl run work --failover          # Allow failover at a usage limit or when the account needs a login
claudectl run -- --resume SESSION_ID   # Forward arguments directly to Claude Code
```

Automatic `use` and `run` choose an eligible account by earliest weekly reset, then most weekly headroom, excluding accounts with 5% or less weekly headroom or extra usage enabled (or unknown). Automatic `run` additionally prefers eligible accounts below 80% five-hour use when one is available.

<details>
<summary>Session restart, renewal, failover, and hold semantics</summary>

- **Authentication recovery** requires that session's own authentication failure and a replacement token. It skips the quiet window and post-cron cooldown. A running turn can defer recovery for up to ten minutes by default (`CLAUDECTL_RESTART_MAX_WAIT_SECS`). Token expiry follows renewal.
- **Renewal and ordinary usage-limit failover** wait two minutes after the session's latest observed cron fire (`CLAUDECTL_RESTART_CRON_COOLDOWN_SECS`).
- **Renewal window:** Ordinary token renewals become eligible only within five minutes of token expiry and retain workload and quiet admission. A new revision alone never triggers a restart.
- **Account failover** normally requires ten continuous minutes of observed quiet. When the overall, Fable, Opus, or Sonnet weekly window is full and its reset is still ahead, current server usage lets the failed turn skip the idle wait, observed quiet, and cron cooldown. Workload, hold, and terminal-input checks still apply.
- **Lost login:** With failover on, a session whose token is rejected or expired moves to another account when the server confirms that its account needs a login. The move skips the quiet window and post-cron cooldown, but it never overrides a running turn, background task or hold. Server errors and timeouts keep the session on its account.
- **Production holds:** Run `claudectl hold start --reason "ticket and step"` inside a supervised run (verify exit status 0) to block every automatic restart (including auth recovery and token expiry) until you run `claudectl hold end`. Stale holds are never cleared automatically.
- **Model preservation & shutdown grace:** Automatic restarts preserve the model ID from the last assistant turn (including after `/model` changes), or fall back to the launch `--model`. Claude receives twenty seconds after `SIGTERM` to save its session before `SIGKILL`.
- **Residual risk:** Idle and quiet observations do not prove all inputs are closed. A hook or new prompt can arrive between the final sample and `SIGTERM` and be cut off; `claudectl` does not collect or replay prompts.

See [Session Behavior](docs/account-server.md#session-behavior) and [Session Settings](docs/session-settings.md) for details.

</details>

### Check Usage and Apply Limit Resets

```sh
claudectl status                     # Local profiles and server accounts in one table
claudectl status --cached            # Read saved usage offline with zero network calls
claudectl status --details           # Show token expiry, stale data, and fetch diagnostics
claudectl status --json              # Stable version 1 JSON report for scripts
claudectl resets                     # List usable limit-reset offers (add --json for scripts)
claudectl reset work --dry-run       # Preview the selected offer before redeeming
claudectl reset work                 # Redeem the selected eligible offer after confirmation
```

A reset requires fresh usage data and a usable offer (an exhausted window including Opus, Sonnet, or Fable weekly limits, or an explicit provider anytime grant). The selector prefers offers that clear an exhausted window over earlier-expiring anytime grants, then chooses the offer closest to expiry; run `--dry-run` first to inspect the exact selected offer. Server accounts redeem through the server's audited, idempotent Apply path; `reset` never runs automatically during session recovery. See [Usage & Capacity Reference](docs/cli-reference.md#check-usage-and-capacity).

### Share an alias with a teammate

A named loan lets a teammate run an approved alias using **their own Claude
login and quota**. Both people need distinct Claude accounts in the same
provider organization. An approval cannot grant a provider seat or transfer
personal subscription capacity.

On the dashboard, choose **Accounts → Lend account → Another login**, enter
your teammate's company email and review the details. They choose their own
login under **Your loans** (or **Loans** when workspace loans are disabled)
and select **Use my login**. You can also open an alias for requests and
approve them individually.

For example, Alex offers the alias for two hours.

```sh
claudectl loans lend work --to teammate@example.com --for 2h
```

The teammate uses their own server account named `team` and the ID from the list.

```sh
claudectl loans list
claudectl loans link LOAN_ID team
claudectl run alex/work
```

Either person can run `claudectl loans end LOAN_ID`. The alias stays available
while another active loan covers the same alias and login. End every overlapping
loan to remove the alias. Both underlying logins stay intact.
See [Account loans](docs/account-server.md#account-loans).

### Manage Accounts, Machines, and Migrations

```sh
claudectl add work                               # Add a Claude account directly on the server
claudectl renew work                             # Run identity-pinned login renewal
claudectl rm work                                # Remove a server account (asks confirmation)
claudectl server devices                         # List enrolled machines for your company user
claudectl server revoke MACHINE_ID               # Stop a machine from obtaining new tokens
claudectl server migrate --all --exclusive-owner # Fenced migration of saved profiles to the server
```

You can also manage accounts, usage, loans, resets, and devices from the account server's browser dashboard. See the [Account Server Guide](docs/account-server.md).

### Unattended Jobs, Lanes, and Pinned Execution

For CI or scheduled tasks, administrators can issue a shared service credential (`claudectl-server service-account issue`) and inject `CLAUDECTL_SERVICE_TOKEN` and `CLAUDECTL_SERVER_URL`:

```sh
claudectl run -- --print "Run the scheduled audit."
claudectl status --json
```

For local single-machine isolation:

```sh
claudectl claude --lane refactor -- --model sonnet
claudectl exec --profile work --min-valid 30m -- claude --print "Summarize diff"
claudectl rate --minutes 10
```

---

## How It Works

```mermaid
flowchart LR
    SHIM["Plain claude (PATH Shim) or claudectl run"] -->|"CLAUDE_CODE_OAUTH_TOKEN (access only)"| CC["Qualified Claude Code Build"]
    CTL["claudectl CLI"] <-->|"Company SSO + machine bearer"| SRV["claudectl-server (Encrypted Vault & Web UI)"]
    SRV <-->|"Multi-replica state & audit log"| PG["PostgreSQL (Optional HA)"]
    CC <-->|"Direct API + local ~/.claude skills & memory"| ANT["Anthropic"]
```

### Safety & Credential Guarantees

- **Access-only server leases.** During normal account-server operation, `claudectl-server` issues short-lived access tokens only and never sends refresh grants to enrolled machines. (During local-profile migration, a fenced local copy remains until the server migration receipt is saved; finish migration and log out any retired live login.)
- **Active profile refresh discipline.** On local profiles, `claudectl` never auto-refreshes the active login so Claude Code retains sole refresh ownership.
- **macOS Keychain preflight.** Before opening OAuth or writing live credentials, `claudectl` verifies Keychain unlock status and hands any prompt directly to `security(1)` without ever reading, passing, or logging your password.
- **Qualified host-config launches.** `server run` hashes a private copy of the Claude build and verifies host-config isolation (`claudectl server qualify`) before passing server tokens.

---

## Troubleshooting

- **Plain `claude` still uses your old host login?** Run `claudectl shim status` and ensure `~/.local/claudectl/bin` appears first in `PATH` (or bypass once with `CLAUDECTL_SHIM=off claude`).
- **Usage table says `Usage check throttled` or stale?** Wait out the recorded HTTP 429 cooldown or read cached figures offline with `claudectl status --cached`. Inspect exact fetch errors with `claudectl status --details`.
- **Automatic restart did not fire during a deployment or long turn?** Check whether a production hold file exists under `~/.claudectl/server/holds/<run-id>.json` (only run `claudectl hold end` after the protected step and cleanup have finished), or tune wait windows with `CLAUDECTL_RESTART_MAX_WAIT_SECS` and `CLAUDECTL_RESTART_CRON_COOLDOWN_SECS`.
- **Need to verify a newly updated Claude Code binary?** Run `claudectl server qualify` to check the build and clear any prior qualification failure. Default `PATH` lookup skips claudectl shims and looks behind the dotfiles wrapper for a native build. An explicit `--claude <shim>` or a `PATH` with only shims is refused.

<details>
<summary>Local paths and environment variables</summary>

| Path / Variable                                    | Purpose                                                            |
| -------------------------------------------------- | ------------------------------------------------------------------ |
| `~/.claudectl/profiles/<alias>/`                   | Local profile `credentials.json` and `account.json`                |
| `~/.claudectl/active`                              | Active local profile marker                                        |
| `~/.claudectl/usage/`                              | Shared usage cache and OS lock (token-digest isolated, no secrets) |
| `~/.local/claudectl/bin/claude`                    | PATH shim installed by `claudectl use` / `claudectl shim install`  |
| `CLAUDECTL_SHIM=off`                               | Bypass the PATH shim and invoke real `claude` directly             |
| `CLAUDECTL_SERVICE_TOKEN` / `CLAUDECTL_SERVER_URL` | Unattended service-account credentials for headless jobs           |
| `CLAUDECTL_RESTART_MAX_WAIT_SECS`                  | Maximum wait before forced auth/renewal restart (default `600`)    |
| `CLAUDECTL_RESTART_CRON_COOLDOWN_SECS`             | Post-cron wait for renewal and ordinary failover (default `120`)   |
| `NO_COLOR`                                         | Any non-empty value disables ANSI colors in terminal tables        |

</details>

---

## Command Reference

| Group                  | Commands                                                                                                                                                     |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| **Daily & Launching**  | `run`, `use`, `status` (`--cached`, `--refresh`, `--details`, `--json`), `hold` (`start`, `end`), `shim`                                                     |
| **Server Accounts**    | `add`, `renew`, `rm`, `server` (`connect`, `accounts`, `login`, `renew`, `run`, `status`, `migrate`, `qualify`, `devices`, `revoke`, `remove`, `disconnect`) |
| **Limit Resets**       | `resets` (`--json`), `reset` (`--dry-run`, `--yes`)                                                                                                          |
| **Local & Automation** | `claude` (`--lane`), `exec` (`--profile`), `rate` (`--minutes`, `--json`), `completions`                                                                     |

Run `claudectl --help` or `claudectl <command> --help` for full usage and flags.

---

## Documentation

| Guide                                                       | Covers                                                                                     |
| ----------------------------------------------------------- | ------------------------------------------------------------------------------------------ |
| [Account Server Guide](docs/account-server.md)              | Company SSO, service accounts, PATH shim, session settings, migration, build qualification |
| [Local Profiles & CLI Reference](docs/cli-reference.md)     | Local profiles, macOS Keychain preflight, `status --json` schema, limit resets, switching  |
| [Session Settings & Diagnostics](docs/session-settings.md)  | Merged `--settings` rules, supervision hooks, restart diagnostics                          |
| [Server Operations Runbook](docs/account-server-runbook.md) | Deploying, operating, and troubleshooting `claudectl-server`                               |
| [Release Census](docs/release-census.md)                    | Read-only check that each starting wrapper tab reached a release                           |
| [Domain Glossary](GLOSSARY.md)                              | Canonical terminology for accounts, sessions, holds, and usage windows                     |

---

## Companion Tools

`claudectl` is part of the Sawmills multi-account AI CLI suite:

| Tool                                             | Target Agent               | Shared Architecture                                                           |
| ------------------------------------------------ | -------------------------- | ----------------------------------------------------------------------------- |
| **claudectl** (this repo)                        | Anthropic Claude Code      | Earliest-weekly-reset selector, plain `claude` shim, holds, PostgreSQL HA     |
| [codexctl](https://github.com/Sawmills/codexctl) | OpenAI Codex CLI & Desktop | Fleet pace, loopback relay recovery, banked resets, `app-auth`, PostgreSQL HA |
| [agyctl](https://github.com/Sawmills/agyctl)     | Google Antigravity (`agy`) | Per-model quota tracking, local proxy failover, resets, IDE & App integration |

---

## Contributing & Security

Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) and [GLOSSARY.md](GLOSSARY.md) before opening a pull request, then verify locally:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features
cargo test --all-targets --features server
```

Report security issues privately by following [SECURITY.md](SECURITY.md).

## License

[Apache-2.0](LICENSE)
