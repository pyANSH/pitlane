# Contributing to Pitlane

Thanks for helping. Issues and pull requests are welcome.

## Before you start

- For anything bigger than a small fix, open an issue first and say what you want to change, so we can agree on the
  shape before you spend time on it.
- Security problems: do not open an issue. See [SECURITY.md](SECURITY.md).

## Working on the code

The program is still called `forge` (crate, command, data folder); the project is Pitlane.

```sh
cargo build                                   # with the window
cargo build --no-default-features             # engine, CLI and MCP only
cargo test
cargo clippy --all-targets -- -D warnings
```

A few timing tests start real processes; if one fails on a busy machine, run it again alone
(`cargo test <name>`) before digging in.

To see your change in the window without opening one, render every screen to PNG files:

```sh
FORGE_SHOTS=/tmp/shots cargo test shots -- --ignored
FORGE_SHOTS_ONLY=settings FORGE_SHOTS=/tmp/shots cargo test shots -- --ignored   # only some screens
```

Set `FORGE_HOME` to a scratch folder when you run a development build by hand, so it doesn't use your real projects
and vault.

## Pull requests

- Keep a pull request to one change, with tests for new behaviour.
- `cargo test` and `cargo clippy --all-targets -- -D warnings` pass (CI runs both on Linux, Windows and macOS).
- Every OS difference goes in `src/platform.rs`.
- Never print, log or return an env value to an agent: agents only ever get names. New output that may contain app
  output goes through `src/redact.rs`.
- Use made-up names in tests and docs (`shop-api`, `storefront`, `example.com`), never real projects, hosts or keys.
  Test secrets must look fake (`sk_test_FAKE...`).
- UI text: short, plain words; say what happens, not how it works.

By contributing you agree that your contribution is licensed under the [Apache License 2.0](LICENSE).
