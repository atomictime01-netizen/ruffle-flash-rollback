# Security and trust boundary

Use trusted source and the bundled synthetic workload. Both servers listen on loopback and serve specific files. The demo can also exchange session descriptions through its in-memory room endpoint. Keep invites private. For an authenticated shared lab, review [SIGNALING.md](SIGNALING.md) before enabling a proxy. The automated network fixture exchanges session descriptions locally. The Flash demo compiles Rally.as with the upstream ASC compiler. Do not substitute untrusted Flash files, forward the server ports or publish traces or browser session data.

The builder executes Rust build scripts and Java from a pinned upstream tree. Use a new checkout, a non-administrator account and an isolated environment. CI uses read-only repository permissions, no persisted checkout credentials and no deployment secrets. Review all workflow and dependency changes before approving any external contribution.

Report suspected vulnerabilities privately through the Security tab if private reporting is enabled. Otherwise request a private contact from a maintainer without disclosing details publicly. Include the revision, impact and a minimal synthetic reproduction. Do not attach credentials, network addresses, game assets or memory dumps. Support covers only the current experimental source revision.
