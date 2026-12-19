# Security Policy

## Supported Versions

Security fixes are applied to the latest minor release on the `main` branch.

| Version | Supported |
| --- | --- |
| `0.4.x` (`main`) | Yes |
| `< 0.4.0` | No |

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately via GitHub Security Advisories:
- Navigate to the repository's **Security** tab → **Advisories** → **Report a vulnerability**.

Include as much detail as possible:
- Affected component (`ferryman-core`, `ferryman-cli`, `ferryman-web`, frontend, or packaging)
- Steps to reproduce or minimal proof of concept
- Impact assessment and any suggested mitigation

We aim to acknowledge reports within 72 hours and coordinate a fix before public disclosure.

## Operational Security Notes

- Keep `FERRYMAN_ALLOW_LOCAL_USER=false` (default) when exposing `ferryman-web` behind a reverse proxy.
- Set `FERRYMAN_SECRET_KEY` to encrypt stored model API keys in SQLite (`ChaCha20-Poly1305`).
- The standalone Docker image runs as non-root user `ferryman` (UID/GID `10001`).
