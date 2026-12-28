//! Building a snapshot: walk `~/.claude`, apply the include/exclude rules,
//! hard-block credentials, optionally scan text configs for secrets, copy the
//! surviving files into the staging `data/` directory, and write a manifest.
//!
//! Staging layout:
//! ```text
//! <staging>/
//! ├── manifest.json
//! └── data/                # mirrors the relevant subtree of ~/.claude
//!     ├── settings.json
//!     ├── CLAUDE.md
//!     └── projects/-home-user-x/session.jsonl
//! ```

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::config::Config;
use crate::error::CcError;
use crate::manifest::{FileEntry, Manifest, ProjectRoot};
use crate::mcp;
use crate::paths;
use crate::redact;
use crate::restore::symlink_on_path;

pub struct SnapshotOptions {
    pub dry_run: bool,
    pub allow_secrets: bool,
    /// `~/.claude.json` to harvest MCP server definitions from, when
    /// `config.include_mcp_servers` is set. `None` skips MCP bundling entirely.
    pub claude_json: Option<PathBuf>,
    /// Profile store to bundle under `ccsync-profiles/` in the snapshot, when
    /// `config.profiles.sync` is set. `None` skips profile bundling.
    pub profiles_root: Option<PathBuf>,
    /// Other coding agents' homes to bundle under their reserved components
    /// (`ccsync-codex/`, ...); only enabled tools are listed by
    /// [`SnapshotOptions::new`]. Empty skips them.
    pub tools: Vec<crate::tools::ToolHome>,
}

impl SnapshotOptions {
    /// Options for a real run, resolving the MCP source file from `config`
    /// (honoring `CLAUDE_CONFIG_DIR`). MCP bundling is skipped when the config
    /// disables it or the source file cannot be located.
    pub fn new(dry_run: bool, allow_secrets: bool, config: &Config) -> Self {
        let claude_json = if config.include_mcp_servers {
            paths::claude_json_file().ok()
        } else {
            None
        };
        let profiles_root = if config.profiles.sync {
            paths::profiles_dir().ok()
        } else {
            None
        };
        SnapshotOptions {
            dry_run,
            allow_secrets,
            claude_json,
            profiles_root,
            tools: crate::tools::homes(config, true),
        }
    }
}

/// File extensions we treat as text and therefore scan for secrets.
pub(crate) const SCANNED_EXTS: &[&str] = &["json", "toml", "md", "yaml", "yml", "env"];

/// True if `path` is a text config that must be secret-scanned before it is
/// captured or applied: a [`SCANNED_EXTS`] extension, or a dotenv file. The
/// latter need a name check because `.env` / `.env.local` have no extension
/// (`Path::extension` treats a leading dot as part of the stem). Shared by
/// snapshot capture and layer vetting so the two can never drift apart.
pub(crate) fn is_scanned_text(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name == ".env" || name.starts_with(".env.") {
        return true;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| SCANNED_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Reject include entries that could escape the claude dir. An include must
/// be a relative path made only of normal components: an absolute entry would
/// make `claude_dir.join` discard the base, and `..` could reach e.g.
/// `~/.claude.json` (OAuth tokens) from outside the captured tree.
fn validate_include(entry: &str) -> Result<()> {
    let path = Path::new(entry);
    let ok = path.components().next().is_some()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    if !ok {
        anyhow::bail!(
            "invalid include entry {entry:?}: must be a relative path inside the \
             claude dir (no absolute paths, `.` or `..` components)"
        );
    }
    Ok(())
}

/// Plan every configured include entry under `claude_dir`, validating each
/// entry first. Symlinks at, above or below an entry are never followed; their
/// rel paths are appended to `symlinks` so callers can report them.
fn plan_includes(
    claude_dir: &Path,
    config: &Config,
    planned: &mut Vec<PlannedFile>,
    symlinks: &mut Vec<String>,
) -> Result<()> {
    for entry in &config.include {
        validate_include(entry)?;
    }
    for entry in &config.include {
        // `todos` is per-session state, gated together with the sessions.
        if (entry == "projects" || entry == "todos") && !config.include_sessions {
            continue;
        }
        // Without the trailing slash, which would make the lookup follow a link.
        let src = claude_dir.join(entry.trim_end_matches('/'));
        if fs::symlink_metadata(&src).is_err() {
            continue;
        }
        plan_path(
            &src,
            claude_dir,
            "",
            &|rel| config.is_excluded(rel),
            &|_| false,
            planned,
            symlinks,
        )?;
    }
    Ok(())
}

/// Resolve everything a snapshot captures — the `~/.claude` includes, the
/// profile store and the enabled tools' homes — into the files to copy and the
/// symlinks skipped along the way (sorted staged-relative paths).
fn plan_all(
    claude_dir: &Path,
    config: &Config,
    opts: &SnapshotOptions,
) -> Result<(Vec<PlannedFile>, Vec<String>)> {
    let mut planned = Vec::new();
    let mut symlinks = Vec::new();
    plan_includes(claude_dir, config, &mut planned, &mut symlinks)?;

    // Bundle the profile store under the reserved `ccsync-profiles/` name so
    // profiles ride along in snapshots; restore routes it back into the local
    // store. The machine-local files (`active.json`, `trusted.json`) never
    // travel.
    if config.profiles.sync {
        if let Some(profiles_root) = opts.profiles_root.as_deref() {
            if profiles_root.is_dir() {
                plan_path(
                    profiles_root,
                    profiles_root,
                    crate::profile::PROFILES_COMPONENT,
                    &|rel| {
                        config.is_excluded(&format!("{}/{rel}", crate::profile::PROFILES_COMPONENT))
                    },
                    &|_| false,
                    &mut planned,
                    &mut symlinks,
                )?;
                let local: Vec<String> = crate::profile::LOCAL_FILES
                    .iter()
                    .map(|f| format!("{}/{f}", crate::profile::PROFILES_COMPONENT))
                    .collect();
                planned.retain(|p| !local.contains(&p.rel));
                symlinks.retain(|l| !local.contains(l));
            }
        }
    }

    for home in &opts.tools {
        plan_tool(home, config, &mut planned, &mut symlinks)?;
    }

    // Several includes can sit under the same link.
    symlinks.sort();
    symlinks.dedup();
    Ok((planned, symlinks))
}

/// Symlinks inside the parts of `claude_dir`, the profile store and the tools'
/// homes that a snapshot with `opts` skips. Links are never followed (a link
/// could point anywhere, including at credentials), so the linked content is
/// not synced; surfacing them lets the user notice instead of losing that
/// state silently. Sorted staged-relative paths.
pub fn skipped_symlinks(
    claude_dir: &Path,
    config: &Config,
    opts: &SnapshotOptions,
) -> Result<Vec<String>> {
    Ok(plan_all(claude_dir, config, opts)?.1)
}

/// Reports copy progress while a snapshot is built. Implemented by the CLI to
/// drive a progress bar; `snapshot::build` itself stays UI-agnostic.
pub trait ProgressSink {
    /// Called once after the full file list is known, before any copying.
    fn start(&self, total_files: u64, total_bytes: u64);
    /// Called after each file is captured, with that file's byte count.
    fn advance(&self, file_bytes: u64);
    /// Called once when capture finishes.
    fn finish(&self);
}

/// A file selected for capture, resolved during the planning pass so progress
/// totals are known before any bytes are read.
struct PlannedFile {
    abs: PathBuf,
    rel: String,
    size: u64,
    /// Gets the transcript secret policy (redact) instead of the config one.
    transcript: bool,
    /// For a file of another tool's home: the tool and its home-relative path
    /// (staged bytes may be transformed, see `tools::staged_bytes`).
    tool: Option<(crate::tools::Tool, String)>,
}

/// Build a snapshot of `claude_dir` into `staging`. Returns the manifest.
pub fn build(
    claude_dir: &Path,
    staging: &Path,
    config: &Config,
    opts: &SnapshotOptions,
) -> Result<Manifest> {
    build_inner(claude_dir, staging, config, opts, None)
}

/// Like [`build`], but reports per-file progress through `progress`.
pub fn build_with_progress(
    claude_dir: &Path,
    staging: &Path,
    config: &Config,
    opts: &SnapshotOptions,
    progress: &dyn ProgressSink,
) -> Result<Manifest> {
    build_inner(claude_dir, staging, config, opts, Some(progress))
}

fn build_inner(
    claude_dir: &Path,
    staging: &Path,
    config: &Config,
    opts: &SnapshotOptions,
    progress: Option<&dyn ProgressSink>,
) -> Result<Manifest> {
    let host = hostname();
    let home = paths::home_dir()?.to_string_lossy().to_string();
    let mut manifest = Manifest::new(host, home);
    manifest.source_home_siblings = dashed_siblings(Path::new(&manifest.source_home));

    let data_root = staging.join("data");
    if !opts.dry_run {
        // Start from a clean staging data dir so removed files don't linger.
        if data_root.exists() {
            fs::remove_dir_all(&data_root)
                .with_context(|| format!("clearing staging dir {}", data_root.display()))?;
        }
        fs::create_dir_all(&data_root)?;
        // Staging now holds this machine's own state again.
        let _ = fs::remove_file(paths::pulled_marker(staging));
    }

    // Plan first: resolve the complete file list (applying include/exclude and
    // the credential hard-block) so progress has an accurate total before any
    // bytes are read or copied.
    // Skipped symlinks are reported separately via `skipped_symlinks`.
    let (planned, _) = plan_all(claude_dir, config, opts)?;

    let total_bytes: u64 = planned.iter().map(|p| p.size).sum();
    if let Some(p) = progress {
        p.start(planned.len() as u64, total_bytes);
    }
    for pf in &planned {
        capture_file(pf, &data_root, config, opts, &mut manifest)?;
        if let Some(p) = progress {
            p.advance(pf.size);
        }
    }
    if let Some(p) = progress {
        p.finish();
    }

    // Record decoded project roots for remapping, even in dry-run. Dashes in
    // encoded names are ambiguous (separator vs literal), so resolve each name
    // against the real working directories this machine knows about: the
    // `projects` keys of `~/.claude.json` first, then the live filesystem,
    // with the naive decode as a last resort.
    if config.include_sessions {
        let projects = claude_dir.join("projects");
        // Sessions behind a symlinked `projects` aren't captured, so their
        // roots aren't recorded either.
        if projects.is_dir() && symlink_on_path(claude_dir, Path::new("projects")).is_none() {
            let known = known_project_paths(opts.claude_json.as_deref());
            for child in fs::read_dir(&projects)? {
                let child = child?;
                if child.file_type()?.is_dir() {
                    let encoded = child.file_name().to_string_lossy().to_string();
                    let decoded_path = known
                        .get(&encoded)
                        .cloned()
                        .or_else(|| {
                            paths::resolve_encoded_on_disk(&encoded)
                                .map(|p| p.to_string_lossy().to_string())
                        })
                        .unwrap_or_else(|| {
                            paths::decode_path(&encoded).to_string_lossy().to_string()
                        });
                    manifest.project_roots.push(ProjectRoot {
                        decoded_path,
                        encoded,
                    });
                }
            }
        }
    }

    // Bundle locally-configured MCP servers from `~/.claude.json` (outside the
    // captured `~/.claude` tree) into a standalone file in the snapshot.
    if config.include_mcp_servers {
        if let Some(claude_json) = &opts.claude_json {
            capture_mcp_servers(claude_json, &data_root, opts, &mut manifest)?;
        }
    }

    if !opts.dry_run {
        manifest.write_to(staging)?;
    }
    Ok(manifest)
}

/// Existing directories beside `home` whose encoded name extends the home's
/// with a dash — `alice-2`, `alice.old`, `alice_work` beside `alice` (every
/// non-alphanumeric character encodes to `-`): exactly the paths whose
/// encoding collides with a path under `home` (see
/// [`Manifest::source_home_siblings`]). A sibling encoding *equal* to the
/// home's (`jean_luc` beside `jean.luc`) is indistinguishable from it and is
/// left out, so it can't shield the home's own mapping.
fn dashed_siblings(home: &Path) -> Vec<String> {
    let (Some(parent), Some(name)) = (home.parent(), home.file_name().and_then(|n| n.to_str()))
    else {
        return Vec::new();
    };
    let prefix = format!("{}-", paths::encode_prefix(name));
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| paths::encode_prefix(n).starts_with(&prefix))
                && e.path().is_dir()
        })
        .map(|e| e.path().to_string_lossy().to_string())
        .collect();
    out.sort();
    out
}

/// Map encoded project-directory names to the real working directories listed
/// in `~/.claude.json`'s `projects` object — the authoritative source, since
/// Claude Code derived the encoded names from exactly these paths.
fn known_project_paths(claude_json: Option<&Path>) -> std::collections::BTreeMap<String, String> {
    let mut known = std::collections::BTreeMap::new();
    let Some(cj) = claude_json else {
        return known;
    };
    let Ok(text) = fs::read_to_string(cj) else {
        return known;
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else {
        return known;
    };
    if let Some(projects) = doc.get("projects").and_then(|p| p.as_object()) {
        // The encoding is many-to-one (`/a/b_c` and `/a/b-c` share a name).
        // On a collision prefer a path that still exists, else the first key.
        for key in projects.keys() {
            let encoded = paths::encode_path(Path::new(key));
            let replace = match known.get(&encoded) {
                None => true,
                Some(prev) => !Path::new(prev).is_dir() && Path::new(key).is_dir(),
            };
            if replace {
                known.insert(encoded, key.clone());
            }
        }
    }
    known
}

/// Extract MCP server definitions from `claude_json` and stage them as
/// `mcp-servers.json`. The serialized blob is secret-scanned like any other
/// config (a server `env` carrying an API key aborts unless `--allow-secrets`).
fn capture_mcp_servers(
    claude_json: &Path,
    data_root: &Path,
    opts: &SnapshotOptions,
    manifest: &mut Manifest,
) -> Result<()> {
    let Some(doc) = mcp::extract(claude_json)? else {
        return Ok(());
    };
    let serialized = serde_json::to_string_pretty(&doc)?;

    if !opts.allow_secrets {
        if let Some(hint) = redact::scan_for_secrets(&serialized) {
            return Err(CcError::SecretDetected {
                file: mcp::MCP_FILE.to_string(),
                hint,
            }
            .into());
        }
    }

    let bytes = serialized.into_bytes();
    manifest.files.push(FileEntry {
        rel_path: mcp::MCP_FILE.to_string(),
        sha256: hex(&Sha256::digest(&bytes)),
        size: bytes.len() as u64,
    });

    if !opts.dry_run {
        let dest = data_root.join(mcp::MCP_FILE);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, &bytes).with_context(|| format!("writing {}", dest.display()))?;
    }
    Ok(())
}

/// Plan the configured entries of another coding agent's home under its
/// reserved component. Its credential files are hard-blocked whatever the
/// config says; session entries follow `include_sessions` and get the
/// transcript secret policy for every scanned text file (a session's YAML
/// metadata discusses the same things its JSONL does).
fn plan_tool(
    home: &crate::tools::ToolHome,
    config: &Config,
    planned: &mut Vec<PlannedFile>,
    symlinks: &mut Vec<String>,
) -> Result<()> {
    let tc = config.tool(home.tool);
    if !tc.enabled || !home.dir.is_dir() {
        return Ok(());
    }
    let include = tc.include_for(home.tool);
    for entry in &include {
        validate_include(entry)?;
    }
    let component = home.tool.component();
    for entry in &include {
        let entry = entry.trim_end_matches('/');
        if home.tool.is_session_path(entry) && !config.include_sessions {
            continue;
        }
        let src = home.dir.join(entry);
        if fs::symlink_metadata(&src).is_err() {
            continue;
        }
        let start = planned.len();
        plan_path(
            &src,
            &home.dir,
            component,
            &|rel| tc.is_excluded(home.tool, rel),
            &|rel| home.tool.is_credential(rel),
            planned,
            symlinks,
        )?;
        for pf in &mut planned[start..] {
            let inner = pf.rel[component.len() + 1..].to_string();
            pf.transcript =
                pf.transcript || (home.tool.is_session_path(&inner) && is_scanned_text(&pf.abs));
            pf.tool = Some((home.tool, inner));
        }
    }
    Ok(())
}

/// Plan every file under `src` (relative to `base`, recorded under
/// `rel_prefix`). `excluded` and `blocked` see the `base`-relative path:
/// excluded files are skipped, blocked ones (a tool's credential files) abort
/// the snapshot like `.credentials.json` does, before any bytes are read.
///
/// Symlinks are never followed, whether below `src`, `src` itself or a
/// directory between `base` and `src`; non-excluded ones are recorded in
/// `symlinks`. `base` itself may be a link: a symlinked `~/.claude` (or tool
/// home, or profile store) is the user's choice of location.
fn plan_path(
    src: &Path,
    base: &Path,
    rel_prefix: &str,
    excluded: &dyn Fn(&str) -> bool,
    blocked: &dyn Fn(&str) -> bool,
    out: &mut Vec<PlannedFile>,
    symlinks: &mut Vec<String>,
) -> Result<()> {
    // `WalkDir` descends into a root that is itself a symlink even with
    // `follow_links(false)`, and never sees links above it: check both here.
    let src_rel = rel_to_base(src, base)?;
    if let Some(link) = symlink_on_path(base, src.strip_prefix(base)?) {
        let link_rel = rel_to_base(&link, base)?;
        if !excluded(&link_rel) && !excluded(&src_rel) {
            symlinks.push(prefixed(rel_prefix, &link_rel));
        }
        return Ok(());
    }

    // Nested git metadata (a skill cloned from its own repo) is skipped
    // wholesale: it can't be committed inside the sync repo (it would become
    // a gitlink and the snapshot would fail integrity on every pull), and the
    // history already lives in that skill's own remote.
    let walk = WalkDir::new(src)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git");
    for entry in walk {
        let entry = entry?;
        let file_type = entry.file_type();
        if !file_type.is_file() && !file_type.is_symlink() {
            continue;
        }
        let abs = entry.path();
        let inner = rel_to_base(abs, base)?;
        let rel = prefixed(rel_prefix, &inner);

        if file_type.is_symlink() {
            // Empty for the walk root when `base` itself is a link.
            if !inner.is_empty() && !excluded(&inner) {
                symlinks.push(rel);
            }
            continue;
        }

        let file_name = abs
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();

        // Hard block: credentials never leave the machine.
        if redact::is_credential_file(&file_name) || blocked(&inner) {
            return Err(CcError::CredentialBlocked(rel).into());
        }

        if excluded(&inner) {
            continue;
        }

        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        out.push(PlannedFile {
            abs: abs.to_path_buf(),
            rel,
            size,
            transcript: is_transcript(abs),
            tool: None,
        });
    }
    Ok(())
}

/// `path` relative to `base`, with `/` separators.
fn rel_to_base(path: &Path, base: &Path) -> Result<String> {
    let stripped = path.strip_prefix(base).with_context(|| {
        format!(
            "{} is outside the snapshot base {}",
            path.display(),
            base.display()
        )
    })?;
    Ok(stripped.to_string_lossy().replace('\\', "/"))
}

/// `inner` under the reserved component `rel_prefix` (empty: no component).
fn prefixed(rel_prefix: &str, inner: &str) -> String {
    if rel_prefix.is_empty() {
        inner.to_string()
    } else {
        format!("{rel_prefix}/{inner}")
    }
}

/// Scan, hash, and (unless dry-run) copy a single planned file into staging.
fn capture_file(
    pf: &PlannedFile,
    data_root: &Path,
    config: &Config,
    opts: &SnapshotOptions,
    manifest: &mut Manifest,
) -> Result<()> {
    use crate::config::TranscriptSecrets;

    let abs = pf.abs.as_path();
    let rel = &pf.rel;

    let mut bytes = fs::read(abs).with_context(|| format!("reading {}", abs.display()))?;
    if let Some((tool, inner)) = &pf.tool {
        if let Some(staged) = crate::tools::staged_bytes(*tool, inner, &bytes) {
            bytes = staged;
        }
    }

    // Secret handling unless explicitly allowed. Scanning goes through
    // `from_utf8_lossy` so a stray invalid byte cannot smuggle an otherwise
    // ASCII secret past the scan.
    if !opts.allow_secrets {
        if pf.transcript {
            match config.transcript_secrets {
                TranscriptSecrets::Ignore => {}
                TranscriptSecrets::Redact => {
                    let text = String::from_utf8_lossy(&bytes);
                    if let Some((redacted, n)) = redact::redact_secrets(&text) {
                        manifest.redacted_spans += n as u64;
                        // Only the staged copy is rewritten; `abs` is untouched.
                        bytes = redacted.into_bytes();
                    }
                }
                TranscriptSecrets::Abort => {
                    if let Some(hint) = redact::scan_for_secrets(&String::from_utf8_lossy(&bytes)) {
                        return Err(CcError::SecretDetected {
                            file: rel.clone(),
                            hint,
                        }
                        .into());
                    }
                }
            }
        } else if is_scanned_text(abs) {
            if let Some(hint) = redact::scan_for_secrets(&String::from_utf8_lossy(&bytes)) {
                return Err(CcError::SecretDetected {
                    file: rel.clone(),
                    hint,
                }
                .into());
            }
        }
    }

    // Hash the (possibly redacted) bytes that actually land in staging, so
    // restore's integrity check matches.
    let sha256 = hex(&Sha256::digest(&bytes));
    manifest.files.push(FileEntry {
        rel_path: rel.clone(),
        sha256,
        size: bytes.len() as u64,
    });

    if !opts.dry_run {
        let dest = data_root.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, &bytes).with_context(|| format!("writing {}", dest.display()))?;
    }
    Ok(())
}

/// Session transcripts get the redact-don't-abort policy.
fn is_transcript(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("jsonl"))
        .unwrap_or(false)
}

/// Top-level entries of `~/.claude` matched by neither `include` nor
/// `exclude`. These are silently dropped from snapshots — surfacing them lets
/// the user classify new Claude Code state instead of losing it unnoticed.
pub fn unclassified_top_level(claude_dir: &Path, config: &Config) -> Vec<String> {
    let Ok(entries) = fs::read_dir(claude_dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|name| {
            !config
                .include
                .iter()
                .any(|i| i.trim_end_matches('/') == name)
                && !config.is_excluded(name)
        })
        .collect();
    out.sort();
    out
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

pub(crate) fn hostname() -> String {
    // $HOSTNAME is a non-exported shell variable on most Linux systems, so
    // env vars alone usually yield nothing; ask the OS directly first.
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: buf is a valid, writable buffer of the stated length;
        // gethostname NUL-terminates on success.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if end > 0 {
                if let Ok(name) = std::str::from_utf8(&buf[..end]) {
                    return name.to_string();
                }
            }
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Convenience used by `restore`/`pull` to confirm a staged snapshot exists.
pub fn require_staged(staging: &Path) -> Result<PathBuf> {
    let data = staging.join("data");
    if !staging.join(crate::manifest::MANIFEST_NAME).exists() || !data.exists() {
        return Err(CcError::NoStagedSnapshot(staging.display().to_string()).into());
    }
    Ok(data)
}

/// Replace `staging` with a snapshot built by `fill` into a fresh sibling
/// dir, swapping it in only once `fill` succeeded and left a manifest behind.
/// A failed pull/import (network error, corrupt or hostile input) therefore
/// leaves the existing staged snapshot untouched instead of half-copied or
/// wiped.
pub fn replace_staging(staging: &Path, fill: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let parent = match staging.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    fs::create_dir_all(&parent)?;
    let tmp = tempfile::Builder::new()
        .prefix(".ccsync-incoming-")
        .tempdir_in(&parent)
        .with_context(|| format!("creating temp dir in {}", parent.display()))?;
    fill(tmp.path())?;
    if !tmp.path().join(crate::manifest::MANIFEST_NAME).is_file() {
        anyhow::bail!(
            "no {} in the incoming snapshot; not a ccsync snapshot",
            crate::manifest::MANIFEST_NAME
        );
    }

    // Swap: move the old staging aside, move the new one in, then drop the
    // old. If the second rename fails, put the old staging back.
    let old = parent.join(format!(".ccsync-staging-old-{}", std::process::id()));
    let had_old = staging.exists();
    if had_old {
        if old.exists() {
            fs::remove_dir_all(&old).ok();
        }
        fs::rename(staging, &old).with_context(|| format!("moving aside {}", staging.display()))?;
    }
    let fresh = tmp.keep();
    if let Err(e) = fs::rename(&fresh, staging) {
        if had_old {
            fs::rename(&old, staging).ok();
        }
        fs::remove_dir_all(&fresh).ok();
        return Err(e).with_context(|| format!("installing {}", staging.display()));
    }
    if had_old {
        fs::remove_dir_all(&old).ok();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn dashed_siblings_lists_only_colliding_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("alice");
        for d in [
            "alice",
            "alice-2",
            "alice-work",
            "alice.old",
            "alice_x",
            "alice2",
            "bob",
        ] {
            fs::create_dir_all(tmp.path().join(d)).unwrap();
        }
        write(&tmp.path().join("alice-file"), "not a dir");
        let got = dashed_siblings(&home);
        // `.` and `_` encode to `-` too, so those siblings collide as well.
        let want: Vec<String> = ["alice-2", "alice-work", "alice.old", "alice_x"]
            .iter()
            .map(|d| tmp.path().join(d).to_string_lossy().to_string())
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn known_project_paths_use_claude_codes_encoding() {
        let tmp = tempfile::tempdir().unwrap();
        let live = tmp.path().join("my_app");
        fs::create_dir_all(&live).unwrap();
        let live = live.to_string_lossy().to_string();
        // `my.app` (gone) and `my_app` (on disk) share one encoded name; the
        // existing directory wins regardless of key order.
        let gone = tmp.path().join("my.app").to_string_lossy().to_string();
        let cj = tmp.path().join(".claude.json");
        write(
            &cj,
            &serde_json::json!({ "projects": { gone.clone(): {}, live.clone(): {} } }).to_string(),
        );
        let known = known_project_paths(Some(&cj));
        let encoded = paths::encode_path(Path::new(&live));
        assert!(
            !encoded.contains('_') && !encoded.contains('.'),
            "{encoded}"
        );
        assert_eq!(known.get(&encoded), Some(&live));
        assert_eq!(known.len(), 1);
    }

    #[test]
    fn replace_staging_keeps_old_snapshot_on_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        write(&staging.join("manifest.json"), "old");
        write(&staging.join("data/settings.json"), "old");

        // A fill that errors midway leaves staging as it was.
        let err = replace_staging(&staging, |fresh| {
            write(&fresh.join("manifest.json"), "new");
            anyhow::bail!("network went away")
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("network went away"));
        assert_eq!(
            fs::read_to_string(staging.join("data/settings.json")).unwrap(),
            "old"
        );

        // So does one that produces no manifest.
        replace_staging(&staging, |fresh| {
            write(&fresh.join("data/settings.json"), "new");
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            fs::read_to_string(staging.join("manifest.json")).unwrap(),
            "old"
        );

        // Success swaps in the new tree whole: stale files do not survive.
        write(&staging.join("data/stale.md"), "stale");
        replace_staging(&staging, |fresh| {
            write(&fresh.join("manifest.json"), "new");
            write(&fresh.join("data/settings.json"), "new");
            Ok(())
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(staging.join("data/settings.json")).unwrap(),
            "new"
        );
        assert!(!staging.join("data/stale.md").exists());
        // No temp or aside dirs are left next to staging.
        let leftovers: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n != "staging")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn captures_includes_and_skips_excludes() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let staging = tmp.path().join("staging");
        write(&claude.join("settings.json"), r#"{"theme":"dark"}"#);
        write(&claude.join("CLAUDE.md"), "# memory");
        write(&claude.join("shell-snapshots/snap.sh"), "echo hi");
        write(
            &claude.join("projects/-home-alice-proj/sess.jsonl"),
            "{\"cwd\":\"/home/alice/proj\"}\n",
        );

        let cfg = Config::default();
        let opts = SnapshotOptions {
            dry_run: false,
            allow_secrets: false,
            claude_json: None,
            profiles_root: None,
            tools: Vec::new(),
        };
        let m = build(&claude, &staging, &cfg, &opts).unwrap();

        let rels: Vec<&str> = m.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(rels.contains(&"settings.json"));
        assert!(rels.contains(&"CLAUDE.md"));
        assert!(rels.contains(&"projects/-home-alice-proj/sess.jsonl"));
        // Excluded machine-local state is not captured.
        assert!(!rels.iter().any(|r| r.starts_with("shell-snapshots")));
        // Project roots recorded for remapping.
        assert_eq!(m.project_roots.len(), 1);
        assert_eq!(m.project_roots[0].decoded_path, "/home/alice/proj");
        // Files actually landed in staging.
        assert!(staging.join("data/settings.json").exists());
    }

    #[test]
    fn hard_blocks_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let staging = tmp.path().join("staging");
        write(&claude.join("settings.json"), "{}");
        write(&claude.join(".credentials.json"), r#"{"token":"x"}"#);
        // Add .credentials.json to includes to prove the hard block wins.
        let mut cfg = Config::default();
        cfg.include.push(".credentials.json".into());
        cfg.exclude.clear();
        let opts = SnapshotOptions {
            dry_run: false,
            allow_secrets: true,
            claude_json: None,
            profiles_root: None,
            tools: Vec::new(),
        };
        let err = build(&claude, &staging, &cfg, &opts).unwrap_err();
        assert!(err.to_string().contains("credential"));
    }

    #[test]
    fn aborts_on_secret_in_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let staging = tmp.path().join("staging");
        write(
            &claude.join("settings.json"),
            concat!(
                r#"{"env":{"ANTHROPIC_API_KEY":"sk-"#,
                r#"abcdefghijklmnopqrstuvwx"}}"#
            ),
        );
        let cfg = Config::default();
        let opts = SnapshotOptions {
            dry_run: false,
            allow_secrets: false,
            claude_json: None,
            profiles_root: None,
            tools: Vec::new(),
        };
        let err = build(&claude, &staging, &cfg, &opts).unwrap_err();
        assert!(err.to_string().contains("secret"));

        // With allow_secrets it succeeds.
        let opts = SnapshotOptions {
            dry_run: false,
            allow_secrets: true,
            claude_json: None,
            profiles_root: None,
            tools: Vec::new(),
        };
        assert!(build(&claude, &staging, &cfg, &opts).is_ok());
    }

    #[test]
    fn redacts_transcript_secrets_in_staged_copy_only() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let staging = tmp.path().join("staging");
        let source = claude.join("projects/-home-a-p/sess.jsonl");
        let original = concat!(
            "{\"cwd\":\"/home/a/p\",\"paste\":\"sk-",
            "abcdefghijklmnopqrstuvwx\"}\n"
        );
        write(&source, original);

        let cfg = Config::default();
        let opts = SnapshotOptions {
            dry_run: false,
            allow_secrets: false,
            claude_json: None,
            profiles_root: None,
            tools: Vec::new(),
        };
        let m = build(&claude, &staging, &cfg, &opts).unwrap();

        assert_eq!(m.redacted_spans, 1);
        let staged =
            fs::read_to_string(staging.join("data/projects/-home-a-p/sess.jsonl")).unwrap();
        assert!(!staged.contains(concat!("sk-", "abcdefghijklmnopqrstuvwx")));
        assert!(staged.contains(crate::redact::REDACTION_MARKER));
        // The source transcript is untouched.
        assert_eq!(fs::read_to_string(&source).unwrap(), original);
        // The manifest hash matches the redacted bytes that were staged.
        let entry = m
            .files
            .iter()
            .find(|f| f.rel_path.ends_with("sess.jsonl"))
            .unwrap();
        use sha2::Digest;
        assert_eq!(entry.sha256, hex(&Sha256::digest(staged.as_bytes())));

        // Abort policy behaves like config files do.
        let cfg = Config {
            transcript_secrets: crate::config::TranscriptSecrets::Abort,
            ..Config::default()
        };
        let err = build(&claude, &staging, &cfg, &opts).unwrap_err();
        assert!(err.to_string().contains("secret"));

        // Ignore policy captures verbatim.
        let cfg = Config {
            transcript_secrets: crate::config::TranscriptSecrets::Ignore,
            ..Config::default()
        };
        let m = build(&claude, &staging, &cfg, &opts).unwrap();
        assert_eq!(m.redacted_spans, 0);
        let staged =
            fs::read_to_string(staging.join("data/projects/-home-a-p/sess.jsonl")).unwrap();
        assert!(staged.contains(concat!("sk-", "abcdefghijklmnopqrstuvwx")));
    }

    #[test]
    fn scans_non_utf8_files_via_lossy_decode() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let staging = tmp.path().join("staging");
        // One invalid byte used to skip the scan entirely; the embedded ASCII
        // key must still abort the snapshot.
        let mut bytes = concat!("{\"k\":\"sk-", "abcdefghijklmnopqrstuvwx\"}")
            .as_bytes()
            .to_vec();
        bytes.push(0xFF);
        fs::create_dir_all(&claude).unwrap();
        fs::write(claude.join("settings.json"), &bytes).unwrap();

        let cfg = Config::default();
        let opts = SnapshotOptions {
            dry_run: false,
            allow_secrets: false,
            claude_json: None,
            profiles_root: None,
            tools: Vec::new(),
        };
        let err = build(&claude, &staging, &cfg, &opts).unwrap_err();
        assert!(err.to_string().contains("secret"), "got: {err:#}");
    }

    #[test]
    fn reports_unclassified_top_level_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        write(&claude.join("settings.json"), "{}");
        write(&claude.join("statsig/x"), "cache");
        write(&claude.join("some-new-state/data.json"), "{}");

        let cfg = Config::default();
        let unclassified = unclassified_top_level(&claude, &cfg);
        assert_eq!(unclassified, vec!["some-new-state".to_string()]);
    }

    #[test]
    fn bundles_mcp_servers_from_claude_json() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let staging = tmp.path().join("staging");
        write(&claude.join("settings.json"), "{}");
        let claude_json = tmp.path().join(".claude.json");
        write(
            &claude_json,
            r#"{"oauthAccount":{"accessToken":"keep-local"},"mcpServers":{"fetch":{"command":"uvx"}}}"#,
        );

        let cfg = Config::default();
        let opts = SnapshotOptions {
            dry_run: false,
            allow_secrets: false,
            claude_json: Some(claude_json),
            profiles_root: None,
            tools: Vec::new(),
        };
        let m = build(&claude, &staging, &cfg, &opts).unwrap();

        assert!(m.files.iter().any(|f| f.rel_path == crate::mcp::MCP_FILE));
        let staged = staging.join("data").join(crate::mcp::MCP_FILE);
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&staged).unwrap()).unwrap();
        assert_eq!(doc["mcpServers"]["fetch"]["command"], "uvx");
        // The OAuth token from ~/.claude.json never enters the snapshot.
        assert!(doc.get("oauthAccount").is_none());
    }

    #[test]
    fn reports_progress_totals() {
        use std::cell::Cell;

        struct CountingSink {
            files: Cell<u64>,
            bytes: Cell<u64>,
            advanced: Cell<u64>,
            finished: Cell<bool>,
        }
        impl ProgressSink for CountingSink {
            fn start(&self, total_files: u64, total_bytes: u64) {
                self.files.set(total_files);
                self.bytes.set(total_bytes);
            }
            fn advance(&self, file_bytes: u64) {
                self.advanced.set(self.advanced.get() + file_bytes);
            }
            fn finish(&self) {
                self.finished.set(true);
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let staging = tmp.path().join("staging");
        write(&claude.join("settings.json"), r#"{"theme":"dark"}"#);
        write(&claude.join("CLAUDE.md"), "# memory");

        let cfg = Config::default();
        let opts = SnapshotOptions {
            dry_run: false,
            allow_secrets: false,
            claude_json: None,
            profiles_root: None,
            tools: Vec::new(),
        };
        let sink = CountingSink {
            files: Cell::new(0),
            bytes: Cell::new(0),
            advanced: Cell::new(0),
            finished: Cell::new(false),
        };
        let m = build_with_progress(&claude, &staging, &cfg, &opts, &sink).unwrap();

        let total: u64 = m.files.iter().map(|f| f.size).sum();
        assert_eq!(sink.files.get(), m.files.len() as u64);
        assert_eq!(sink.bytes.get(), total);
        assert_eq!(sink.advanced.get(), total);
        assert!(sink.finished.get());
    }

    #[test]
    fn mcp_bundling_disabled_by_config() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let staging = tmp.path().join("staging");
        write(&claude.join("settings.json"), "{}");
        let claude_json = tmp.path().join(".claude.json");
        write(
            &claude_json,
            r#"{"mcpServers":{"fetch":{"command":"uvx"}}}"#,
        );

        let cfg = Config {
            include_mcp_servers: false,
            ..Config::default()
        };
        let opts = SnapshotOptions {
            dry_run: false,
            allow_secrets: false,
            claude_json: Some(claude_json),
            profiles_root: None,
            tools: Vec::new(),
        };
        let m = build(&claude, &staging, &cfg, &opts).unwrap();
        assert!(!m.files.iter().any(|f| f.rel_path == crate::mcp::MCP_FILE));
    }

    fn plain_opts() -> SnapshotOptions {
        SnapshotOptions {
            dry_run: false,
            allow_secrets: false,
            claude_json: None,
            profiles_root: None,
            tools: Vec::new(),
        }
    }

    fn tool_opts(tool: crate::tools::Tool, dir: &Path) -> SnapshotOptions {
        SnapshotOptions {
            tools: vec![crate::tools::ToolHome {
                tool,
                dir: dir.to_path_buf(),
            }],
            ..plain_opts()
        }
    }

    #[test]
    fn captures_codex_home_without_credentials_or_trust() {
        use crate::tools::Tool;
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        fs::create_dir_all(&claude).unwrap();
        let codex = tmp.path().join(".codex");
        write(&codex.join("auth.json"), r#"{"OPENAI_API_KEY":"x"}"#);
        write(
            &codex.join("config.toml"),
            "model = \"o3\"\n[projects.\"/Users/a/p\"]\ntrust_level = \"trusted\"\n",
        );
        write(&codex.join("AGENTS.md"), "be terse");
        write(&codex.join("prompts/fix.md"), "fix it");
        write(
            &codex.join("sessions/2026/01/02/rollout-1.jsonl"),
            concat!(
                "{\"cwd\":\"/Users/a/p\",\"t\":\"sk-",
                "abcdefghijklmnopqrstuvwxyz\"}\n"
            ),
        );
        write(&codex.join("state_5.sqlite"), "db");
        write(&codex.join("log/codex-tui.log"), "log");
        let staging = tmp.path().join("staging");

        // Disabled (the default): nothing from the tool is captured.
        let m = build(
            &claude,
            &staging,
            &Config::default(),
            &tool_opts(Tool::Codex, &codex),
        )
        .unwrap();
        assert!(m
            .files
            .iter()
            .all(|f| !f.rel_path.starts_with("ccsync-codex")));

        let mut cfg = Config::default();
        cfg.codex.enabled = true;
        let m = build(&claude, &staging, &cfg, &tool_opts(Tool::Codex, &codex)).unwrap();
        let mut rels: Vec<&str> = m.files.iter().map(|f| f.rel_path.as_str()).collect();
        rels.sort();
        assert_eq!(
            rels,
            [
                "ccsync-codex/AGENTS.md",
                "ccsync-codex/config.toml",
                "ccsync-codex/prompts/fix.md",
                "ccsync-codex/sessions/2026/01/02/rollout-1.jsonl",
            ]
        );
        let data = staging.join("data/ccsync-codex");
        let conf = fs::read_to_string(data.join("config.toml")).unwrap();
        assert!(
            conf.contains("o3") && !conf.contains("trust_level"),
            "{conf}"
        );
        let sess = fs::read_to_string(data.join("sessions/2026/01/02/rollout-1.jsonl")).unwrap();
        assert!(sess.contains(crate::redact::REDACTION_MARKER), "{sess}");
        assert_eq!(m.redacted_spans, 1);
        // The source is untouched.
        assert!(fs::read_to_string(codex.join("config.toml"))
            .unwrap()
            .contains("trust_level"));

        // Sessions follow include_sessions.
        cfg.include_sessions = false;
        let m = build(&claude, &staging, &cfg, &tool_opts(Tool::Codex, &codex)).unwrap();
        assert!(m.files.iter().all(|f| !f.rel_path.contains("sessions/")));
    }

    #[test]
    fn hard_blocks_tool_credentials_even_when_included() {
        use crate::tools::Tool;
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        fs::create_dir_all(&claude).unwrap();
        let copilot = tmp.path().join(".copilot");
        write(&copilot.join("config.json"), r#"{"logged_in_users":[]}"#);
        let mut cfg = Config::default();
        cfg.copilot.enabled = true;
        cfg.copilot.include = Some(vec!["config.json".into()]);
        cfg.copilot.exclude = Some(Vec::new());
        let err = build(
            &claude,
            &tmp.path().join("s"),
            &cfg,
            &tool_opts(Tool::Copilot, &copilot),
        )
        .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<CcError>(),
                Some(CcError::CredentialBlocked(_))
            ),
            "{err:#}"
        );
    }

    #[test]
    fn captures_copilot_home_and_redacts_session_metadata() {
        use crate::tools::Tool;
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        fs::create_dir_all(&claude).unwrap();
        let copilot = tmp.path().join(".copilot");
        write(&copilot.join("config.json"), r#"{"auth":"t"}"#);
        write(&copilot.join("permissions-config.json"), "{}");
        write(&copilot.join("settings.json"), r#"{"model":"x"}"#);
        write(&copilot.join("mcp-config.json"), r#"{"mcpServers":{}}"#);
        write(&copilot.join("agents/rev.agent.md"), "review");
        write(&copilot.join("pkg/universal/app.js"), "cache");
        // Session YAML discussing a secret is redacted, not an abort.
        write(
            &copilot.join("session-state/abc/workspace.yaml"),
            concat!(
                "cwd: /Users/a/p\nsummary: token ghp_",
                "0123456789abcdefghij0123\n"
            ),
        );
        let mut cfg = Config::default();
        cfg.copilot.enabled = true;
        let staging = tmp.path().join("staging");
        let m = build(&claude, &staging, &cfg, &tool_opts(Tool::Copilot, &copilot)).unwrap();
        let mut rels: Vec<&str> = m.files.iter().map(|f| f.rel_path.as_str()).collect();
        rels.sort();
        assert_eq!(
            rels,
            [
                "ccsync-copilot/agents/rev.agent.md",
                "ccsync-copilot/mcp-config.json",
                "ccsync-copilot/session-state/abc/workspace.yaml",
                "ccsync-copilot/settings.json",
            ]
        );
        let yaml = fs::read_to_string(
            staging.join("data/ccsync-copilot/session-state/abc/workspace.yaml"),
        )
        .unwrap();
        assert!(yaml.contains(crate::redact::REDACTION_MARKER), "{yaml}");

        // A secret in a tool's config file still aborts.
        write(
            &copilot.join("mcp-config.json"),
            concat!(r#"{"k":"sk-"#, r#"abcdefghijklmnopqrstuvwxyz"}"#),
        );
        let err = build(&claude, &staging, &cfg, &tool_opts(Tool::Copilot, &copilot)).unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<CcError>(),
                Some(CcError::SecretDetected { .. })
            ),
            "{err:#}"
        );
    }

    #[test]
    fn scans_extensionless_dotenv_files() {
        assert!(is_scanned_text(Path::new("a/.env")));
        assert!(is_scanned_text(Path::new("a/.env.local")));
        assert!(is_scanned_text(Path::new("a/prod.env")));
        assert!(is_scanned_text(Path::new("settings.json")));
        assert!(!is_scanned_text(Path::new("a/.envrc")));
        assert!(!is_scanned_text(Path::new("a/bin.dat")));

        for name in [".env", ".env.local"] {
            let tmp = tempfile::tempdir().unwrap();
            let claude = tmp.path().join("claude");
            let staging = tmp.path().join("staging");
            write(
                &claude.join("skills/tool").join(name),
                concat!("OPENAI_API_KEY=sk-", "abcdefghijklmnopqrstuvwx\n"),
            );
            let err = build(&claude, &staging, &Config::default(), &plain_opts()).unwrap_err();
            assert!(err.to_string().contains("secret"), "{name}: got {err:#}");
        }
    }

    #[test]
    fn rejects_include_entries_escaping_claude_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("home/.claude");
        let staging = tmp.path().join("staging");
        write(&claude.join("settings.json"), "{}");
        // A sibling `~/.claude.json` with OAuth tokens must stay unreachable.
        write(
            &tmp.path().join("home/.claude.json"),
            r#"{"oauthAccount":{"accessToken":"x"}}"#,
        );
        let abs = tmp.path().join("home/.claude.json");
        for bad in [
            "../.claude.json".to_string(),
            "skills/../../.claude.json".to_string(),
            abs.to_string_lossy().to_string(),
            "/etc".to_string(),
            "./settings.json".to_string(),
            String::new(),
        ] {
            let mut cfg = Config::default();
            cfg.include.push(bad.clone());
            let err = build(&claude, &staging, &cfg, &plain_opts()).unwrap_err();
            assert!(
                err.to_string().contains("invalid include entry"),
                "{bad:?}: got {err:#}"
            );
            assert!(skipped_symlinks(&claude, &cfg, &plain_opts()).is_err());
        }
        // Nested relative entries remain fine.
        let mut cfg = Config::default();
        cfg.include.push("plugins/config".into());
        cfg.include.push("rules/".into());
        build(&claude, &staging, &cfg, &plain_opts()).unwrap();
    }

    #[test]
    fn hard_blocks_claude_json_inside_claude_dir() {
        // e.g. CLAUDE_CONFIG_DIR puts `.claude.json` inside the claude dir.
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let staging = tmp.path().join("staging");
        write(&claude.join(".claude.json"), r#"{"oauthAccount":{}}"#);
        let mut cfg = Config::default();
        cfg.include.push(".claude.json".into());
        let mut opts = plain_opts();
        opts.allow_secrets = true;
        let err = build(&claude, &staging, &cfg, &opts).unwrap_err();
        assert!(err.to_string().contains("credential"), "got: {err:#}");
    }

    #[cfg(unix)]
    #[test]
    fn reports_skipped_symlinks_without_following_them() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let staging = tmp.path().join("staging");
        let outside = tmp.path().join("outside");
        write(&claude.join("skills/real/SKILL.md"), "# real");
        write(&outside.join("SKILL.md"), "# linked");
        write(&outside.join("note.md"), "linked file");
        std::os::unix::fs::symlink(&outside, claude.join("skills/linked")).unwrap();
        std::os::unix::fs::symlink(outside.join("note.md"), claude.join("skills/note.md")).unwrap();
        // Excluded links are not reported.
        write(&claude.join("plugins/config.json"), "{}");
        std::os::unix::fs::symlink(&outside, claude.join("plugins/cache")).unwrap();

        let cfg = Config::default();
        let m = build(&claude, &staging, &cfg, &plain_opts()).unwrap();
        let rels: Vec<&str> = m.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(rels.contains(&"skills/real/SKILL.md"));
        assert!(!rels.iter().any(|r| r.starts_with("skills/linked")));
        assert!(!rels.contains(&"skills/note.md"));

        let skipped = skipped_symlinks(&claude, &cfg, &plain_opts()).unwrap();
        assert_eq!(skipped, vec!["skills/linked", "skills/note.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_include_roots_are_skipped_and_reported() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let staging = tmp.path().join("staging");
        let dots = tmp.path().join("dots");
        write(&dots.join("x/SKILL.md"), "# linked");
        write(&dots.join("y/SKILL.md"), "# linked");
        write(&dots.join("-home-alice-proj/s.jsonl"), "{}\n");
        write(&claude.join("settings.json"), "{}");
        // An include root, one with a trailing slash, a dangling one, the
        // parent of two includes, and excluded ones.
        for link in ["skills", "rules", "a", "projects", "hidden", "b"] {
            symlink(&dots, claude.join(link)).unwrap();
        }
        symlink(tmp.path().join("gone"), claude.join("commands")).unwrap();
        let cfg = Config {
            include: [
                "settings.json",
                "skills",
                "rules/",
                "commands",
                "a/x",
                "a/y",
                "projects",
                "hidden",
                "b/x",
            ]
            .map(String::from)
            .to_vec(),
            exclude: vec!["hidden".into(), "b/x".into()],
            ..Config::default()
        };

        let expected = ["a", "commands", "projects", "rules", "skills"];
        let m = build(&claude, &staging, &cfg, &plain_opts()).unwrap();
        let rels: Vec<&str> = m.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(rels, ["settings.json"]);
        assert!(!staging.join("data/skills").exists());
        assert!(m.project_roots.is_empty());
        assert_eq!(
            skipped_symlinks(&claude, &cfg, &plain_opts()).unwrap(),
            expected
        );

        // A symlinked claude dir is a supported setup, not a skipped link.
        let link = tmp.path().join("claude-link");
        symlink(&claude, &link).unwrap();
        write(&claude.join("agents/real.md"), "# real");
        let mut cfg = cfg;
        cfg.include.push("agents".into());
        let m = build(&link, &staging, &cfg, &plain_opts()).unwrap();
        let rels: Vec<&str> = m.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(rels, ["settings.json", "agents/real.md"]);
        assert_eq!(
            skipped_symlinks(&link, &cfg, &plain_opts()).unwrap(),
            expected
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_in_tool_homes_and_profile_store_are_skipped_and_reported() {
        use crate::tools::Tool;
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        fs::create_dir_all(&claude).unwrap();
        let dots = tmp.path().join("dots");
        write(&dots.join("fix.md"), "linked");
        let codex = tmp.path().join("codex");
        write(&codex.join("AGENTS.md"), "be terse");
        symlink(&dots, codex.join("prompts")).unwrap();
        let store = tmp.path().join("profiles");
        write(&store.join("work/CLAUDE.md"), "# work");
        symlink(&dots, store.join("work/skills")).unwrap();
        // Machine-local store files never travel, so they aren't reported.
        symlink(dots.join("fix.md"), store.join("active.json")).unwrap();
        // Both roots are themselves reached through a link.
        let (codex_link, store_link) = (tmp.path().join("codex-l"), tmp.path().join("store-l"));
        symlink(&codex, &codex_link).unwrap();
        symlink(&store, &store_link).unwrap();

        let mut cfg = Config::default();
        cfg.codex.enabled = true;
        cfg.profiles.sync = true;
        for (codex, store) in [(&codex, &store), (&codex_link, &store_link)] {
            let opts = SnapshotOptions {
                profiles_root: Some(store.clone()),
                ..tool_opts(Tool::Codex, codex)
            };
            let m = build(&claude, &tmp.path().join("staging"), &cfg, &opts).unwrap();
            let rels: Vec<&str> = m.files.iter().map(|f| f.rel_path.as_str()).collect();
            assert_eq!(
                rels,
                ["ccsync-profiles/work/CLAUDE.md", "ccsync-codex/AGENTS.md"]
            );
            assert_eq!(
                skipped_symlinks(&claude, &cfg, &opts).unwrap(),
                ["ccsync-codex/prompts", "ccsync-profiles/work/skills"]
            );
        }
    }

    #[test]
    fn skips_nested_git_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        write(&claude.join("skills/x/SKILL.md"), "skill");
        write(&claude.join("skills/x/.git/HEAD"), "ref: refs/heads/main");
        write(&claude.join("skills/x/.git/objects/ab/cd"), "blob");
        write(&claude.join("skills/y/.git"), "gitdir: ../../elsewhere");
        write(&claude.join("skills/y/SKILL.md"), "skill");
        std::env::set_var("HOME", tmp.path());
        let staging = tmp.path().join("staging");
        let m = build(
            &claude,
            &staging,
            &Config::default(),
            &SnapshotOptions {
                dry_run: false,
                allow_secrets: false,
                claude_json: None,
                profiles_root: None,
                tools: Vec::new(),
            },
        )
        .unwrap();
        let rels: Vec<&str> = m.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(rels.contains(&"skills/x/SKILL.md"));
        assert!(rels.contains(&"skills/y/SKILL.md"));
        assert!(!rels.iter().any(|r| r.contains(".git")), "{rels:?}");
        assert!(!staging.join("data/skills/x/.git").exists());
    }
}
