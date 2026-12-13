# Security policy

## Reporting a vulnerability

Please report security problems **privately**, through GitHub's security advisories:
[Report a vulnerability](https://github.com/pyANSH/pitlane/security/advisories/new) (the repository's **Security**
tab, then **Report a vulnerability**).

Do not open a public issue or pull request for a vulnerability. Include what you found, how to reproduce it, and the
version (`forge --version`) and operating system. You will get an answer within a week; once a fix is released, the
advisory is published and you are credited unless you prefer not to be.

## What counts

Pitlane's promises are the ones in the README's security model. Especially interesting:

- an agent (through MCP, the CLI or the API) getting an env value from the vault, or a value passing the redactor;
- a production action or another window-only action done without the person's click;
- anything reaching the engine from outside `127.0.0.1` without a credential, or a share exposing more than the app
  that was shared;
- an update accepted without a valid signature from the release key.

The guard hook (`forge hook guard-env`) is a guard against accidents, not a security boundary: a way around it alone
is a bug worth reporting, but not a vulnerability.

## Supported versions

Only the latest release gets security fixes.
