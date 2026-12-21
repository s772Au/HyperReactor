# Security and responsible use

HyperReactor is early-stage software. A host can operate a device, persist observations and invoke configured programs. Test with disposable local fixtures and review the capabilities of every configured component.

## Reporting a vulnerability

Use **Security → Report a vulnerability** on the GitHub repository when private reporting is enabled. If this option is unavailable, open a public issue asking for a private contact channel. Leave out the vulnerability details, exploit, live target, secrets and sensitive data until a private channel is available.

Include the affected revision, platform, expected boundary, minimal synthetic reproducer and impact. The current main branch is the focus for fixes. There is no stable support window or response-time guarantee.

## Operator checklist

- Use an isolated browser profile and a local test page. Keep the control panel on loopback. Never expose it to a shared network.
- The local reaction fixture relaxes URL-scheme and unidentified-target checks. Never reuse these exceptions for external pages. The browser test redirects the model to a loopback fixture. The standalone JSON file selects an external provider.
- Treat programs, workers and build scripts as trusted code. Do not compile or run unreviewed submissions inside a host that has credentials or user data. This release offers no general sandbox for untrusted code.
- Grant only the necessary rights, bound duration and firing count, and test cancellation. Revoking a grant cannot reverse an effect that has already occurred.
- Treat model requests, raw event feeds, panel dumps, browser captures, recovery files and SQLite databases as private. Redaction is incomplete by nature. Replace personal input with deterministic synthetic data before sharing a reproducer.
- If a credential is accidentally exposed, revoke or rotate it with its issuer first. Avoid repeating it in issues, commits and logs.

See the [policy engine](docs/SECURITY.md) and [context access control](docs/CONTEXT-ACL.md) for implementation details.
