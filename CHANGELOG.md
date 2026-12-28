# Changelog

## 0.1.1

### Security

- **A `settings.json` that ccsync couldn't parse was installed without asking.**
  A restore asks before it adds hooks and other commands, but skipped the
  question when the incoming file wasn't strict JSON; one comment was enough.
  This affects restores, layers and profile switches in 0.1.0. It takes someone
  who can write to your sync repo, an archive you import or a layer you use.
  A restore or layer with such a file is now refused, and a profile switch
  always asks.
- An include such as `skills` that is itself a symlink is no longer followed
  into the snapshot.

### Added

- Codex CLI and Copilot CLI support, off by default: set `enabled = true` under
  `[codex]` or `[copilot]`. Their credentials are never synced.
- `ccsync daemon --env-file`, which reads the service's environment file as
  data.

### Changed

- The launchd agent no longer runs `/bin/sh` to read `service.env`. Something a
  shell would expand, such as `$HOME`, is now an error in that file. On macOS,
  run `ccsync service install` again to switch; an agent installed by 0.1.0
  keeps working until then.
- A snapshot in a newer format than this version knows is refused.

### Fixed

- Sessions of projects whose path has a `.`, `_`, space or non-ASCII character,
  or is very long, were missed in snapshots or restored where Claude Code
  doesn't look.

## 0.1.0

First release.
