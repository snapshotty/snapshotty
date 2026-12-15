# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| `1.0.x` | Yes |

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues.**

Instead, please use [GitHub Private Vulnerability Reporting](https://github.com/snapshotty/snapshotty/security/advisories/new) on this repository.

When submitting a report, please include:

- A clear description of the vulnerability and its potential impact.
- Exact steps to reproduce (or a minimal proof-of-concept).
- Snapshotty version (`snapshotty --version`), Linux distribution, and display server (Wayland / X11).
- Any suggested fix or mitigation, if you have one.

### Response Timeline

- **Acknowledgment**: Within 72 hours of receiving your report.
- **Triage & Assessment**: Within 7 days, including severity evaluation and remediation plan.
- **Disclosure**: Coordinated disclosure once a fix is ready and released.

## Security Architecture Highlights

Snapshotty handles screen pixels, clipboard data, local files, cloud credentials, and AI/automation triggers, so security boundaries are built into the architecture:

- **IPC Caller Authorization**: The Unix domain socket (`snapshotty.sock`) verifies peer process identity via kernel credentials (`SO_PEERCRED` / `/proc`) and enforces explicit caller approval before permitting headless captures, recordings, or automations.
- **MCP Session Gating**: `snapshotty mcp` requires a time-limited session token issued by Snapshotty; unauthenticated stdio invocations are rejected.
- **Untrusted Deep Link Hardening**: External `snapshotty://automation/run` invocations strip `file=` query parameters to prevent untrusted websites or apps from exfiltrating arbitrary local files through automations.
- **Secret Protection**: Cloud tokens and API keys are stored in the desktop Secret Service (keyring) when one is available, excluded from exported TOML configs, and encrypted with AES-256-GCM + PBKDF2 in `.snapshottycloud` transfer archives. Without a keyring they fall back to `.vault.enc` (AES-256-GCM, mode `0600`) in the data directory. That vault's key is derived from `/etc/machine-id` and your user id, which any process running as you can read, so it protects a copy of the file that leaves your machine (a backup, a synced folder) but **not** against a process already running as your user. Secrets found in the vault are moved into the keyring as soon as one is available.
- **Local AI Isolation & Consent**: Local AI providers enforce loopback-only endpoints, and remote AI endpoints require explicit per-host user consent before sending screenshots or audio transcripts.
