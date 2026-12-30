# ccsync in Blood

A port of ccsync to [Blood](https://blood-lang.org) 0.0.27. It has every command of the Rust version
and reads and writes the same config, staging directory, manifest, profile store, archives and sync
repo, so machines can mix the two. It is a program of its own: it needs `git` for syncing, and
nothing from the Rust version.

Blood is pre-alpha, and its crypto library is unaudited. The Rust version is still the one to rely on.

## What it does

- `init`, `snapshot`, `status`, `push`, `pull`, `restore`, `diff`, `history`, `machines`, `rollback`
  and `backup`, with the flags of the Rust version
- encrypted archives: `export`, `import` and `--archive`
- `profile` and `layer`
- `tui`
- `daemon`, `service` and `install`
- Codex and Copilot state, when enabled in the config

Archives are ordinary passphrase-encrypted [age](https://age-encryption.org) files: `age -d` opens
them. Blood's standard library has the ciphers but no scrypt, so `scrypt.blood` is our own, tested
against RFC 7914. Neither it nor `age.blood` has been audited. For archives that leave your
machines, use the Rust version.

It differs from the Rust version on purpose in a few places:

- A failed snapshot leaves the previous one in staging.
- `init` and `push` edit the config in place, keeping comments and keys they don't know.
- `restore` refuses a snapshot whose `settings.json` doesn't parse, since its commands can't be vetted.
  Switching to a profile with such a file asks first.
- Control characters in commands awaiting approval are spelled out.
- Archives always use scrypt work factor 18. The Rust version picks one to suit the machine. Both
  read the other's; this one refuses factors above 22.

Not tested: the launchd agent on macOS, and the systemd unit under a real systemd. The tests check
the unit file and the commands against a stand-in `systemctl`.

## Build and test

```sh
cd blood
blood build ccsync.main -o ./ccsync
blood check --all-errors && blood test && blood lint
```

`tests/parity.py` runs both binaries on the same scratch homes and compares the results, including
each one restoring what the other pushed. It also drives both terminal interfaces if tmux is
installed, and opens the archives with `age` if that is:

```sh
cargo build --release
python3 blood/tests/parity.py target/release/ccsync blood/ccsync
```
