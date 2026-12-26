# ccsync in Blood

A port of ccsync's core to [Blood](https://blood-lang.org) 0.0.23. It reads and writes the same
config, staging directory, manifest and sync repo as the Rust version, so machines can mix the two.

Blood is pre-alpha. The Rust version is still the complete one, and the one to rely on.

## What it does

`init`, `snapshot`, `status`, `push`, `pull` (`--from`, `--at`), `restore`, `diff` (`--remote`),
`history`, `machines`, `rollback` and `backup`, with the flags of the Rust version.

Not ported:

- encrypted archives (`export`, `import`, `--archive`)
- `profile` commands (the profile store still travels with snapshots)
- `layer`, `tui`, `daemon`, `service`, `install`
- Codex and Copilot state. With `[codex]` or `[copilot]` enabled, `snapshot` refuses to run, since
  pushing without that state would drop it from the backup. `restore` skips it with a warning.

It differs from the Rust version on purpose in a few places:

- An include entry that is itself a symlink is skipped and reported, like any other link.
- A failed snapshot leaves the previous one in staging.
- `init` and `push` edit the config in place, keeping comments and keys they don't know.
- `restore` refuses a snapshot whose `settings.json` doesn't parse, since its commands can't be vetted.
- Control characters in commands awaiting approval are spelled out.

## Build and test

```sh
cd blood
blood build ccsync.main -o ./ccsync
blood check --all-errors && blood test && blood lint
```

`tests/parity.py` runs both binaries on the same scratch homes and compares the results, including
each one restoring what the other pushed:

```sh
cargo build
python3 blood/tests/parity.py target/debug/ccsync blood/ccsync
```
