# Security Policy

## Reporting a Vulnerability

Do not open public GitHub issues for security vulnerabilities, token leaks, Keychain handling flaws, authentication bypasses, or privilege escalation bugs.

Instead, report vulnerabilities privately using [GitHub Security Advisories](https://github.com/Sawmills/claudectl/security/advisories/new) on `Sawmills/claudectl`.

Include as much of the following as you can:

- Affected `claudectl` or `claudectl-server` version and platform (macOS or Linux)
- Mode involved (account server, PATH shim, service account, local profiles, or Keychain)
- Minimal reproduction steps or proof of concept
- Any redacted diagnostics or `claudectl status --details` output (never include tokens or secrets)

## Security Boundaries

`claudectl` is designed around strict credential boundaries:

- **Refresh grants stay on the account server.** Enrolled machines receive short-lived access tokens only.
- **No password handling.** macOS Keychain unlock prompts are handed directly to `security(1)`; `claudectl` never reads, stores, or logs Keychain passwords.
- **Host-config build qualification.** `server run` hashes a single private copy of Claude Code and verifies isolation before passing server tokens.
- **Audited server actions.** Machine revocations, service-account rotations, and limit resets are recorded without raw token values.

## Supported Versions

Security fixes are released on the latest `0.1.x` tag from `main`.
