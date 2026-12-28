# Security

## Reporting a problem

Please don't put the details of a vulnerability in a public issue. Open one that says only that you
found a security problem and in which part, and we'll agree on a private way to send the rest.

Only the newest release and `main` get fixes.

## What ccsync protects

ccsync copies Claude Code state between machines. Credential files never leave the machine, text is
scanned for secrets first, archives are always encrypted, and restoring asks before it installs
hooks or anything else that runs. The scan is best effort: look at `ccsync status` before the first
push. A snapshot, a sync repo and a shared layer are all treated as untrusted input.

## What a scanner will point at

- **Programs it runs.** `git` for syncing, `systemctl` or `launchctl` for the service, `ps` to check
  whose a process id is, and itself as the background daemon. Arguments are passed as a list, never
  through a shell, and `git` may only use ssh, https, http and local files. The service's
  environment file is read as data and never run.
- **Cryptography in `blood/`.** The Blood port writes [age](https://age-encryption.org) archives with
  Blood's own ciphers and our own scrypt (`blood/scrypt.blood`). None of it has been audited. Use the
  Rust version for archives that leave your machines; it uses the `age` crate.
- **libc and FFI in `blood/`.** ccsync declares no C functions. The terminal interface needs raw mode
  and the window size, which Blood's `terminal` and `tui` packages get from libc, so `package.blood`
  allows FFI for those two and `main` provides `std.os.Libc`.
- **Strings shaped like keys.** The tests of the secret scanner need some. They are made up, and
  belong to nobody. The Rust tests spell them in two parts, so that scanners don't report them.
