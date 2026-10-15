# Security policy

Aura is a local Matrix client for one account. Its threat model — what is
trusted, what is stored, and what is deliberately not promised — is in
[docs/security.md](docs/security.md). Read that first; most questions about
tokens, the recovery key and the local socket are answered there.

## Supported versions

Aura is pre-1.0 (0.1.0, alpha). Only the latest release is supported, and fixes
land on `main`; there are no backports to older `0.1.x` builds.

## Reporting a vulnerability

Please report privately, not in a public issue:

- Use GitHub's **private vulnerability reporting** on this repository
  (Security → Report a vulnerability). That opens a private advisory only the
  maintainers can see.
- If that is unavailable to you, open a public issue saying only that you have a
  security report and asking for a private channel. Do not put the details in the
  issue.

Include what makes the report actionable: the affected version (`aura --version`),
a description, steps to reproduce, and the impact you see.

## What is in scope

- The Rust crates: `aura-matrix` (CLI), `aura-matrix-tui`, `aura-matrix-daemon`,
  `aura-matrix-core` and `aura-matrix-theme`.
- The Omarchy bar widget and theme hook under `omarchy/`.
- Anything that leaks the access token, the recovery key, a password, message
  content, or the local socket to another user or process.

## What is not in scope

These are known and accepted, and documented in [docs/security.md](docs/security.md):

- Logout does not revoke the device on the homeserver.
- The homeserver sees room metadata and anything not end-to-end encrypted.
- A message that arrives before its room key is not re-delivered on reload.
- An attacker who already runs as your user, or who can read the `0600` session
  file, has your session; Aura cannot defend against that.
- Vulnerabilities in `matrix-sdk`, the TLS provider, or the desktop's MIME
  handlers (which `xdg-open` uses). Report those upstream.

## Response

This is a small, mostly single-maintainer project, so there is no formal SLA. A
report is acknowledged when it is read; fixes ship in a normal release, and the
advisory is published once a fix is available.
