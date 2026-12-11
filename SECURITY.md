# Security Policy

## Supported versions

Only the latest release gets security fixes. archcast 0.5 and newer use protocol 3 (post-quantum
session keys, end-to-end encrypted video, sound and chat); older versions should be updated.

## Reporting a vulnerability

Please report privately, not in a public issue: send an email to support@tecklac.com, or use
GitHub's **Report a vulnerability** (Security tab) on this repository. Include the version, the
platform and the steps to reproduce. You will get an answer within a few days.

## Scope

In scope: the link and its authentication, the key exchange, the encryption of video, sound and
chat, secret handling and clipboard clearing, the in-memory log, the updater and its signature
checks, privilege use by the installers and the Tailscale setup.

The design is described in [README.md > Security design](README.md#security-design).
