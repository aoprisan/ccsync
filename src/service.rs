//! Background backup service.
//!
//! `ccsync daemon` runs a foreground loop that, on a fixed interval, builds a
//! sanitized snapshot of `~/.claude` and publishes it to the destination
//! configured in the `[service]` table — either the git `remote` or a
//! timestamped encrypted archive. It is pure orchestration over the existing
//! `snapshot`, `git`, and `archive` modules; no new transport logic lives here.
//!
//! `ccsync service install|uninstall|status` registers that loop with the
//! platform service manager (a systemd **user** unit on Linux, a launchd agent
//! on macOS) so it runs on login/boot. Each tick's archive lands under
//! `~/.config/ccsync/backups` by default, so `ccsync tui` lists them with no
//! extra wiring.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Local};

use crate::archive;
use crate::config::{Config, ServiceConfig, ServiceDestination};
use crate::git;
use crate::paths;
use crate::snapshot::{self, SnapshotOptions};

/// Run a single snapshot+publish cycle and return a one-line human summary.
pub fn run_once(config: &Config) -> Result<String> {
    let claude = paths::claude_dir()?;
    // The daemon stages into its own dir: sharing the interactive staging
    // would let a tick replace a pulled snapshot the user is about to restore.
    let staging = paths::daemon_staging_dir()?;
    let opts = SnapshotOptions::new(false, config.service.allow_secrets, config);
    let manifest = snapshot::build(&claude, &staging, config, &opts)?;
    let files = manifest.files.len();

    match config.service.destination {
        ServiceDestination::Git => {
            let remote = git::resolve_remote(None, config.remote.as_deref())?;
            git::push(&remote, &staging, &config.effective_machine_id())?;
            Ok(format!("pushed {files} files to {remote}"))
        }
        ServiceDestination::Archive => {
            let pass = archive::passphrase_from_env()?;
            let dir = archive_dir(config)?;
            let out = dir.join(archive_filename(Local::now()));
            archive::create(&staging, &out, &pass)?;
            Ok(format!("wrote {files} files to {}", out.display()))
        }
    }
}

/// Put the variables of an environment file into this process's environment, so
/// that everything after it, `git` included, sees them. A missing file is fine:
/// it is optional. Call this before any thread starts.
pub fn load_env_file(path: &Path) -> Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    for (key, value) in parse_env_file(&text).with_context(|| format!("in {}", path.display()))? {
        std::env::set_var(key, value);
    }
    Ok(())
}

/// The variables an environment file sets: `KEY=value` lines, with an optional
/// `export`, blank lines and `#` comments.
///
/// The file is data and never runs. Its format is the part of shell syntax
/// where a shell would give the same values; anything a shell would expand,
/// split or run is refused, because taking it literally could silently change
/// a passphrase. Errors name the line only, since its text may be a secret.
fn parse_env_file(text: &str) -> Result<Vec<(String, String)>> {
    let mut vars = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let (key, raw) = line
            .split_once('=')
            .filter(|(key, _)| is_env_name(key))
            .with_context(|| format!("line {}: expected KEY=value", i + 1))?;
        let value = env_value(raw).with_context(|| {
            format!(
                "line {}: put the value in single quotes; it is not run through a shell",
                i + 1
            )
        })?;
        vars.push((key.to_string(), value));
    }
    Ok(vars)
}

fn is_env_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// One value without its quotes, or `None` if a shell would do more with it.
fn env_value(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let quoted = |q: char| raw.strip_prefix(q)?.strip_suffix(q);
    if let Some(inner) = quoted('\'') {
        return (!inner.contains('\'')).then(|| inner.to_string());
    }
    if let Some(inner) = quoted('"') {
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' | '$' | '`' => return None,
                '\\' => match chars.next()? {
                    e @ ('"' | '$' | '`' | '\\') => out.push(e),
                    other => out.extend(['\\', other]),
                },
                c => out.push(c),
            }
        }
        return Some(out);
    }
    let plain = !raw.contains(|c: char| c.is_whitespace() || "'\"\\$`&|;<>()".contains(c))
        && !raw.starts_with('~')
        && !raw.contains(":~");
    plain.then(|| raw.to_string())
}

/// Run the background loop in the foreground until the process is terminated.
///
/// Per-tick errors are logged and swallowed so a transient failure (offline
/// remote, missing passphrase) never tears the daemon down — the service
/// manager keeps it alive and the next tick retries.
pub fn run_daemon(config: &Config) -> Result<()> {
    if !config.service.enabled {
        log("service.enabled is false in config.toml; nothing to do");
        log("set `enabled = true` under [service] to start automatic backups");
        return Ok(());
    }

    let minutes = config.service.interval_minutes.max(1);
    log(&format!(
        "daemon starting: every {minutes}m, destination = {}",
        destination_label(config.service.destination)
    ));

    loop {
        match run_once(config) {
            Ok(summary) => log(&format!("ok: {summary}")),
            Err(e) => log(&format!("error: {e:#}")),
        }
        std::thread::sleep(Duration::from_secs(minutes * 60));
    }
}

/// Resolve the directory for archive-destination backups: the configured
/// `service.backup_dir`, else ccsync's managed backups directory.
pub fn archive_dir(config: &Config) -> Result<PathBuf> {
    match &config.service.backup_dir {
        Some(dir) => Ok(dir.clone()),
        None => Ok(paths::backups_dir()?),
    }
}

/// Timestamped archive filename, e.g. `claude-backup-20260617-142530.tar.gz.age`.
///
/// The `.tar.gz.age` suffix matches the convention `archive::create` produces
/// and the `.age` filter `backups::collect_archives` lists, so daemon-written
/// archives appear in the TUI automatically.
pub fn archive_filename(now: DateTime<Local>) -> String {
    format!("claude-backup-{}.tar.gz.age", now.format("%Y%m%d-%H%M%S"))
}

fn destination_label(dest: ServiceDestination) -> &'static str {
    match dest {
        ServiceDestination::Git => "git",
        ServiceDestination::Archive => "archive",
    }
}

/// Timestamped log line to stdout, captured by journald / launchd logs.
fn log(msg: &str) {
    println!(
        "[ccsync {}] {msg}",
        Local::now().format("%Y-%m-%dT%H:%M:%S")
    );
}

/// Print the destination-specific reminder about secrets the service manager
/// will not inherit from an interactive shell.
fn warn_about_secrets(service: &ServiceConfig) {
    match service.destination {
        ServiceDestination::Archive => {
            let env = paths::service_env_file()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "<config>/ccsync/service.env".into());
            println!(
                "note: archive backups need CCSYNC_PASSPHRASE, which the service does NOT\n      \
                 inherit from your shell. The installed unit reads {env}\n      \
                 — create it with:\n        \
                 printf 'CCSYNC_PASSPHRASE=your-passphrase\\n' > {env} && chmod 600 {env}"
            );
        }
        ServiceDestination::Git => {
            println!(
                "note: git push relies on your SSH keys / credential helper, which a background\n      \
                 service may not have. Prefer an HTTPS remote with a stored credential, or ensure\n      \
                 the agent can reach your key."
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Linux: systemd user unit
// ---------------------------------------------------------------------------

/// Render the systemd user unit that runs `ccsync daemon`.
///
/// `Wants=` is required alongside `After=` — `After` alone only orders
/// against network-online.target if something else pulls it in. The optional
/// (`-` prefixed) EnvironmentFile carries secrets like `CCSYNC_PASSPHRASE`
/// that a user unit does not inherit from any shell.
///
/// Both paths are escaped for the unit-file syntax (see [`systemd_quote`] and
/// [`systemd_escape_specifiers`]), so a binary under e.g.
/// `/opt/My Tools/100%/ccsync` still runs exactly that file.
#[cfg(target_os = "linux")]
pub fn systemd_unit(exec_path: &Path, env_file: &Path) -> Result<String> {
    Ok(format!(
        "[Unit]\n\
         Description=ccsync background backup of ~/.claude\n\
         Wants=network-online.target\n\
         After=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         EnvironmentFile=-{env}\n\
         ExecStart={exec} daemon\n\
         Restart=on-failure\n\
         RestartSec=30\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exec = systemd_quote(&unit_path_str(exec_path)?),
        env = systemd_escape_specifiers(&unit_path_str(env_file)?),
    ))
}

/// A path as text for a generated service file. Non-UTF-8 paths and control
/// characters (a newline would end the directive and start a new one) have no
/// safe spelling there, so they are refused rather than mangled.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
fn unit_path_str(path: &Path) -> Result<String> {
    let s = path
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", path.display()))?;
    if s.chars().any(char::is_control) {
        anyhow::bail!(
            "{s:?} contains a control character; it cannot be written into a service file"
        );
    }
    Ok(s.to_string())
}

/// Double `%` so systemd does not expand it as a unit specifier.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn systemd_escape_specifiers(s: &str) -> String {
    s.replace('%', "%%")
}

/// Quote one `ExecStart=` word: systemd splits on whitespace, honors
/// C-style escapes inside double quotes, and expands `%` specifiers and `$`
/// variables anywhere on the line.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn systemd_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(target_os = "linux")]
fn systemd_unit_path() -> Result<PathBuf> {
    let base = dirs::config_dir().context("locating ~/.config")?;
    Ok(base.join("systemd").join("user").join("ccsync.service"))
}

#[cfg(target_os = "linux")]
pub fn install(config: &Config) -> Result<()> {
    let exe = std::env::current_exe().context("resolving the ccsync executable path")?;
    let unit_path = systemd_unit_path()?;
    if let Some(parent) = unit_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&unit_path, systemd_unit(&exe, &paths::service_env_file()?)?)
        .with_context(|| format!("writing {}", unit_path.display()))?;
    println!("wrote systemd unit to {}", unit_path.display());

    let _ = run_tool("systemctl", &["--user", "daemon-reload"]);
    match run_tool(
        "systemctl",
        &["--user", "enable", "--now", "ccsync.service"],
    ) {
        Ok(_) => println!("enabled and started ccsync.service"),
        Err(e) => {
            println!("could not enable the service automatically ({e})");
            println!("enable it manually with: systemctl --user enable --now ccsync.service");
            println!("(headless? you may need: loginctl enable-linger $USER)");
        }
    }
    warn_about_secrets(&config.service);
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn uninstall() -> Result<()> {
    let _ = run_tool(
        "systemctl",
        &["--user", "disable", "--now", "ccsync.service"],
    );
    let unit_path = systemd_unit_path()?;
    if unit_path.exists() {
        std::fs::remove_file(&unit_path)
            .with_context(|| format!("removing {}", unit_path.display()))?;
        println!("removed {}", unit_path.display());
    } else {
        println!("no systemd unit found at {}", unit_path.display());
    }
    let _ = run_tool("systemctl", &["--user", "daemon-reload"]);
    Ok(())
}

#[cfg(target_os = "linux")]
fn report_unit_status() -> Result<()> {
    let unit_path = systemd_unit_path()?;
    println!(
        "unit: {} ({})",
        unit_path.display(),
        if unit_path.exists() {
            "installed"
        } else {
            "not installed"
        }
    );
    match run_tool(
        "systemctl",
        &["--user", "--no-pager", "status", "ccsync.service"],
    ) {
        Ok(out) => print!("{out}"),
        Err(e) => println!("systemctl status unavailable ({e})"),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// macOS: launchd agent
// ---------------------------------------------------------------------------

/// Render the launchd agent plist that runs `ccsync daemon`.
///
/// launchd has no EnvironmentFile equivalent, so the daemon reads the optional
/// service.env (secrets like `CCSYNC_PASSPHRASE`) itself, see
/// [`load_env_file`]. ThrottleInterval keeps a crash-looping daemon from
/// restarting on launchd's 10s floor.
#[cfg(target_os = "macos")]
pub fn launchd_plist(exec_path: &Path) -> Result<String> {
    let home = dirs::home_dir().context("locating the home directory")?;
    render_launchd_plist(exec_path, &paths::service_env_file()?, &home)
}

/// The plist body behind [`launchd_plist`], with every location passed in so
/// it is testable on any platform.
///
/// No shell is involved: each path is an argument of its own, and every string
/// is XML-escaped so none can break out of the plist.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn render_launchd_plist(exec_path: &Path, env_file: &Path, home: &Path) -> Result<String> {
    let log = home.join("Library").join("Logs").join("ccsync.log");
    let args = [
        unit_path_str(exec_path)?,
        "daemon".to_string(),
        "--env-file".to_string(),
        unit_path_str(env_file)?,
    ];
    let args: String = args
        .iter()
        .map(|a| format!("\t\t<string>{}</string>\n", xml_escape(a)))
        .collect();
    let log = xml_escape(&unit_path_str(&log)?);
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\t<string>com.ccsync.daemon</string>\n\
         \t<key>ProgramArguments</key>\n\t<array>\n\
         {args}\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\t<true/>\n\
         \t<key>KeepAlive</key>\n\t<true/>\n\
         \t<key>ThrottleInterval</key>\n\t<integer>60</integer>\n\
         \t<key>StandardOutPath</key>\n\t<string>{log}</string>\n\
         \t<key>StandardErrorPath</key>\n\t<string>{log}</string>\n\
         </dict>\n\
         </plist>\n",
    ))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn launchd_plist_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("locating the home directory")?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join("com.ccsync.daemon.plist"))
}

#[cfg(target_os = "macos")]
pub fn install(config: &Config) -> Result<()> {
    let exe = std::env::current_exe().context("resolving the ccsync executable path")?;
    let plist_path = launchd_plist_path()?;
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&plist_path, launchd_plist(&exe)?)
        .with_context(|| format!("writing {}", plist_path.display()))?;
    println!("wrote launchd agent to {}", plist_path.display());

    // Unload any prior copy first so a re-install picks up changes.
    let _ = run_tool("launchctl", &["unload", &plist_path.to_string_lossy()]);
    match run_tool("launchctl", &["load", "-w", &plist_path.to_string_lossy()]) {
        Ok(_) => println!("loaded com.ccsync.daemon"),
        Err(e) => {
            println!("could not load the agent automatically ({e})");
            println!(
                "load it manually with: launchctl load -w {}",
                plist_path.display()
            );
        }
    }
    warn_about_secrets(&config.service);
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn uninstall() -> Result<()> {
    let plist_path = launchd_plist_path()?;
    let _ = run_tool("launchctl", &["unload", &plist_path.to_string_lossy()]);
    if plist_path.exists() {
        std::fs::remove_file(&plist_path)
            .with_context(|| format!("removing {}", plist_path.display()))?;
        println!("removed {}", plist_path.display());
    } else {
        println!("no launchd agent found at {}", plist_path.display());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn report_unit_status() -> Result<()> {
    let plist_path = launchd_plist_path()?;
    println!(
        "agent: {} ({})",
        plist_path.display(),
        if plist_path.exists() {
            "installed"
        } else {
            "not installed"
        }
    );
    match run_tool("launchctl", &["list", "com.ccsync.daemon"]) {
        Ok(out) => print!("{out}"),
        Err(e) => println!("launchctl status unavailable ({e})"),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Other platforms
// ---------------------------------------------------------------------------

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn install(_config: &Config) -> Result<()> {
    Err(crate::error::CcError::ServiceUnsupportedPlatform.into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn uninstall() -> Result<()> {
    Err(crate::error::CcError::ServiceUnsupportedPlatform.into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn report_unit_status() -> Result<()> {
    println!("no supported service manager on this platform");
    Ok(())
}

// ---------------------------------------------------------------------------
// Detached "nohup/screen" mode: run the daemon in the background without a
// service manager. Tracked by a pidfile; output goes to a logfile you can tail.
// ---------------------------------------------------------------------------

/// Report installed-unit state (platform-specific) plus the detached-daemon
/// state (the `service start` background process).
pub fn status() -> Result<()> {
    report_detached_status();
    report_unit_status()
}

/// Read the recorded daemon PID, if a (parseable) pidfile exists.
fn read_pid() -> Option<i32> {
    let path = paths::daemon_pidfile().ok()?;
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Whether `pid` names a live process. Always false off Unix (no detach there).
fn pid_is_running(pid: i32) -> bool {
    #[cfg(unix)]
    {
        // Signal 0 performs error checking without actually sending a signal:
        // success (or EPERM) means the process exists.
        let rc = unsafe { libc::kill(pid, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Best-effort check that `pid` is actually a ccsync process. PIDs are
/// recycled by the OS, so a stale pidfile can end up naming an unrelated
/// process — `stop` must never SIGTERM that.
fn pid_is_ccsync(pid: i32) -> bool {
    // Linux: /proc/<pid>/cmdline is authoritative and cheap.
    if let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        let first = cmdline.split(|&b| b == 0).next().unwrap_or(&[]);
        return String::from_utf8_lossy(first).contains("ccsync");
    }
    // Elsewhere (macOS/BSD): ask ps.
    #[cfg(unix)]
    {
        if let Ok(out) = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
        {
            if out.status.success() {
                return String::from_utf8_lossy(&out.stdout).contains("ccsync");
            }
        }
    }
    false
}

/// A live process that is really ours.
fn pid_is_our_daemon(pid: i32) -> bool {
    pid_is_running(pid) && pid_is_ccsync(pid)
}

/// Outcome of trying to take exclusive ownership of the daemon pidfile.
enum PidfileClaim {
    /// The pidfile was created exclusively by us; write the PID into it.
    Claimed,
    /// A live ccsync daemon already owns it.
    Running(i32),
}

/// Atomically claim the pidfile: `create_new` is the lock, so two concurrent
/// `service start` invocations cannot both proceed. A pidfile naming a dead
/// or non-ccsync process is stale and gets cleared (one retry).
///
/// The whole check-clear-create sequence runs under an exclusive `flock` on a
/// sibling `.lock` file (so one start can't delete another's fresh claim as
/// "stale"), and the claim is written with our own PID right away (so it
/// never reads as an empty, stale file before the child's PID replaces it).
fn claim_pidfile(path: &Path) -> Result<PidfileClaim> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _lock = crate::lock::exclusive(&path.with_extension("pid.lock"))?;
    for _ in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut f) => {
                f.write_all(std::process::id().to_string().as_bytes())
                    .with_context(|| format!("writing {}", path.display()))?;
                return Ok(PidfileClaim::Claimed);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let pid = std::fs::read_to_string(path)
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok());
                match pid {
                    Some(pid) if pid_is_our_daemon(pid) => {
                        return Ok(PidfileClaim::Running(pid));
                    }
                    _ => {
                        // Dead process, PID reuse, or garbage: stale.
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
            Err(e) => {
                return Err(e).with_context(|| format!("creating {}", path.display()));
            }
        }
    }
    anyhow::bail!(
        "could not claim {} (another `service start` racing?)",
        path.display()
    )
}

fn report_detached_status() {
    match read_pid() {
        Some(pid) if pid_is_our_daemon(pid) => {
            println!("detached daemon: running (pid {pid})");
            if let Ok(log) = paths::daemon_logfile() {
                println!("  logs: {}", log.display());
            }
        }
        Some(pid) => println!("detached daemon: not running (stale pidfile, pid {pid})"),
        None => println!("detached daemon: not running"),
    }
}

/// Start the daemon detached in the background (nohup-style): redirect output to
/// the logfile, detach from the controlling terminal so it survives logout, and
/// record the PID so `service stop`/`status` can find it.
#[cfg(unix)]
pub fn start(config: &Config) -> Result<()> {
    use std::os::unix::process::CommandExt;

    if !config.service.enabled {
        println!("service.enabled is false in config.toml; not starting");
        println!("set `enabled = true` under [service] first");
        return Ok(());
    }
    let pid_path = paths::daemon_pidfile()?;
    match claim_pidfile(&pid_path)? {
        PidfileClaim::Running(pid) => {
            println!("daemon already running (pid {pid}); use `ccsync service stop` first");
            return Ok(());
        }
        PidfileClaim::Claimed => {}
    }

    let exe = std::env::current_exe().context("resolving the ccsync executable path")?;
    let log_path = paths::daemon_logfile()?;
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening log {}", log_path.display()))?;
    let log_err = log.try_clone()?;

    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log))
        .stderr(std::process::Stdio::from(log_err));
    // Start a new session so the child has no controlling terminal and won't be
    // killed by SIGHUP when the shell exits — the same effect as `nohup`.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = match cmd.spawn().context("spawning the detached daemon") {
        Ok(child) => child,
        Err(e) => {
            // Release the claim so the next start is not blocked by an empty file.
            let _ = std::fs::remove_file(&pid_path);
            return Err(e);
        }
    };
    let pid = child.id();

    std::fs::write(&pid_path, pid.to_string())
        .with_context(|| format!("writing {}", pid_path.display()))?;

    println!("started ccsync daemon detached (pid {pid})");
    println!("  logs: {}  (tail -f to follow)", log_path.display());
    println!("  stop: ccsync service stop");
    Ok(())
}

/// Stop a detached daemon by sending SIGTERM to the recorded PID.
#[cfg(unix)]
pub fn stop() -> Result<()> {
    let pid_path = paths::daemon_pidfile()?;
    let Some(pid) = read_pid() else {
        println!(
            "no daemon pidfile at {}; nothing to stop",
            pid_path.display()
        );
        return Ok(());
    };
    if !pid_is_running(pid) {
        println!("daemon (pid {pid}) is not running; clearing stale pidfile");
        let _ = std::fs::remove_file(&pid_path);
        return Ok(());
    }
    if !pid_is_ccsync(pid) {
        println!(
            "pid {pid} is alive but is not a ccsync process (PID reuse after a crash?); \
             clearing the stale pidfile without signalling it"
        );
        let _ = std::fs::remove_file(&pid_path);
        return Ok(());
    }
    let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
    if rc != 0 {
        return Err(anyhow::anyhow!(
            "failed to signal pid {pid}: {}",
            std::io::Error::last_os_error()
        ));
    }
    let _ = std::fs::remove_file(&pid_path);
    println!("stopped ccsync daemon (pid {pid})");
    Ok(())
}

#[cfg(not(unix))]
pub fn start(_config: &Config) -> Result<()> {
    Err(crate::error::CcError::ServiceUnsupportedPlatform.into())
}

#[cfg(not(unix))]
pub fn stop() -> Result<()> {
    Err(crate::error::CcError::ServiceUnsupportedPlatform.into())
}

/// Run a service-manager command, returning its stdout or an error carrying
/// stderr. Used best-effort by install/uninstall/status.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_tool(bin: &str, args: &[&str]) -> Result<String> {
    use anyhow::anyhow;
    let out = std::process::Command::new(bin)
        .args(args)
        .output()
        .with_context(|| format!("running `{bin} {}`", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("{bin} {}: {}", args.join(" "), stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn with_config_dir<T>(dir: &std::path::Path, f: impl FnOnce() -> T) -> T {
        // `dirs::config_dir()` reads `$XDG_CONFIG_HOME` on Linux but
        // `$HOME/Library/Application Support` on macOS, so redirect both —
        // otherwise these tests write into the real user config dir on macOS.
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let prev_home = std::env::var("HOME").ok();
        std::env::set_var("XDG_CONFIG_HOME", dir);
        std::env::set_var("HOME", dir);
        let out = f();
        match prev_xdg {
            Some(p) => std::env::set_var("XDG_CONFIG_HOME", p),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_home {
            Some(p) => std::env::set_var("HOME", p),
            None => std::env::remove_var("HOME"),
        }
        out
    }

    #[test]
    fn archive_filename_uses_age_suffix_and_timestamp() {
        let now = Local
            .with_ymd_and_hms(2026, 6, 17, 14, 25, 30)
            .single()
            .unwrap();
        let name = archive_filename(now);
        assert_eq!(name, "claude-backup-20260617-142530.tar.gz.age");
        // `.age` is what backups::collect_archives filters on.
        assert!(name.ends_with(".age"));
    }

    #[test]
    fn archive_dir_defaults_to_backups_dir() {
        let tmp = tempfile::tempdir().unwrap();
        with_config_dir(tmp.path(), || {
            let config = Config::default();
            assert_eq!(archive_dir(&config).unwrap(), paths::backups_dir().unwrap());
        });
    }

    #[test]
    fn archive_dir_honors_explicit_backup_dir() {
        let mut config = Config::default();
        config.service.backup_dir = Some(PathBuf::from("/mnt/ext/backups"));
        assert_eq!(
            archive_dir(&config).unwrap(),
            PathBuf::from("/mnt/ext/backups")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn systemd_unit_runs_daemon() {
        let unit = systemd_unit(
            Path::new("/usr/local/bin/ccsync"),
            Path::new("/home/u/.config/ccsync/service.env"),
        )
        .unwrap();
        assert!(unit.contains("ExecStart=\"/usr/local/bin/ccsync\" daemon"));
        assert!(unit.contains("WantedBy=default.target"));
        // After= alone does not pull the target in; Wants= is required.
        assert!(unit.contains("Wants=network-online.target"));
        assert!(unit.contains("After=network-online.target"));
        // Optional env file so a missing one is not a start failure.
        assert!(unit.contains("EnvironmentFile=-/home/u/.config/ccsync/service.env"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn systemd_unit_escapes_unusual_paths() {
        let unit = systemd_unit(
            Path::new("/opt/My Tools/100%/$HOME/a\\b\"c/ccsync"),
            Path::new("/home/u/50% off/service.env"),
        )
        .unwrap();
        assert!(
            unit.contains("ExecStart=\"/opt/My Tools/100%%/$$HOME/a\\\\b\\\"c/ccsync\" daemon\n")
        );
        assert!(unit.contains("EnvironmentFile=-/home/u/50%% off/service.env\n"));
        // A newline would inject a new directive; it is refused outright.
        let err = systemd_unit(
            Path::new("/opt/x\nExecStartPre=/bin/evil/ccsync"),
            Path::new("/e"),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("control character"));
    }

    #[cfg(unix)]
    #[test]
    fn claim_pidfile_clears_stale_and_respects_live_daemon() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("daemon.pid");

        // Fresh claim succeeds and leaves the file in place as the lock.
        assert!(matches!(
            claim_pidfile(&path).unwrap(),
            PidfileClaim::Claimed
        ));
        assert!(path.exists());
        // The claim already names a live ccsync process (us), so a racing
        // start sees a running daemon instead of an empty "stale" file.
        assert!(matches!(
            claim_pidfile(&path).unwrap(),
            PidfileClaim::Running(_)
        ));

        // A pidfile naming a dead process is stale: cleared and re-claimed.
        std::fs::write(&path, "2147483646").unwrap();
        assert!(matches!(
            claim_pidfile(&path).unwrap(),
            PidfileClaim::Claimed
        ));

        // Garbage content is stale too.
        std::fs::write(&path, "not-a-pid").unwrap();
        assert!(matches!(
            claim_pidfile(&path).unwrap(),
            PidfileClaim::Claimed
        ));

        // Our own PID is alive and its binary contains "ccsync" (the test
        // binary), so it reads as a running daemon.
        std::fs::write(&path, std::process::id().to_string()).unwrap();
        assert!(matches!(
            claim_pidfile(&path).unwrap(),
            PidfileClaim::Running(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn pid_identity_check_rejects_non_ccsync_processes() {
        // PID 1 (init/systemd/launchd) is alive but is not ccsync.
        assert!(pid_is_running(1));
        assert!(!pid_is_ccsync(1));
        // The test process itself is a ccsync binary.
        assert!(pid_is_ccsync(std::process::id() as i32));
    }

    #[test]
    fn env_file_values_are_data() {
        let text = "\n# note\nA=plain/+=#x\n export B='it is $HOME `x`'\r\nC=\"a \\\"b\\\" \\$c \\n\"\nD=\nA=last\n";
        let vars = parse_env_file(text).unwrap();
        let vars: Vec<_> = vars.iter().map(|(k, v)| (&k[..], &v[..])).collect();
        assert_eq!(
            vars,
            [
                ("A", "plain/+=#x"),
                ("B", "it is $HOME `x`"),
                ("C", "a \"b\" $c \\n"),
                ("D", ""),
                ("A", "last"),
            ]
        );
    }

    #[test]
    fn env_file_refuses_what_a_shell_would_run_or_expand() {
        for line in [
            "touch pwned",
            "A=$(touch pwned)",
            "A=`id`",
            "A=$HOME",
            "A=\"$HOME\"",
            "A=~/x",
            "A=/a:~/b",
            "A=x; id",
            "A=hunter2 # note",
            "A= hunter2",
            "A='a'b'",
            "A='",
            "A=\"a\\\"",
            "A=a\\ b",
            "A='a\tb'",
            "1A=x",
            "A B=x",
            "=x",
        ] {
            let err = parse_env_file(&format!("OK=1\n{line}\n")).expect_err(line);
            let err = format!("{err:#}");
            assert!(err.contains("line 2"), "{line}: {err}");
            assert!(!err.contains("hunter2"), "a value leaked: {err}");
        }
    }

    #[test]
    fn a_missing_env_file_is_fine() {
        let tmp = tempfile::tempdir().unwrap();
        load_env_file(&tmp.path().join("none")).unwrap();
        // Unreadable is not the same as missing.
        assert!(load_env_file(tmp.path()).is_err());
    }

    #[test]
    fn launchd_plist_runs_daemon() {
        let plist = render_launchd_plist(
            Path::new("/usr/local/bin/ccsync"),
            Path::new("/Users/u/Library/Application Support/ccsync/service.env"),
            Path::new("/Users/u"),
        )
        .unwrap();
        assert!(plist.contains("<string>/usr/local/bin/ccsync</string>"));
        assert!(plist.contains(
            "\t\t<string>daemon</string>\n\t\t<string>--env-file</string>\n\t\t<string>/Users/u/Library/Application Support/ccsync/service.env</string>\n"
        ));
        assert!(!plist.contains("/bin/sh"));
        assert!(plist.contains("com.ccsync.daemon"));
        assert!(plist.contains("<string>/Users/u/Library/Logs/ccsync.log</string>"));
    }

    #[test]
    fn launchd_plist_keeps_hostile_paths_inert() {
        let exe = "/Users/u/it's <odd> & \"quoted\"/$(touch pwned)/ccsync";
        let plist = render_launchd_plist(
            Path::new(exe),
            Path::new("/Users/u/env'file"),
            Path::new("/Users/a&b"),
        )
        .unwrap();
        // XML-escaped, and passed as its own argument.
        assert!(plist.contains(
            "<string>/Users/u/it&apos;s &lt;odd&gt; &amp; &quot;quoted&quot;/$(touch pwned)/ccsync</string>"
        ));
        assert!(plist.contains("<string>/Users/u/env&apos;file</string>"));
        assert!(plist.contains("<string>/Users/a&amp;b/Library/Logs/ccsync.log</string>"));
        // A newline would still be one argument, but refuse it for symmetry
        // with the systemd unit.
        assert!(
            render_launchd_plist(Path::new("/a\nb/ccsync"), Path::new("/e"), Path::new("/h"))
                .is_err()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launchd_plist_uses_real_locations() {
        let plist = launchd_plist(Path::new("/usr/local/bin/ccsync")).unwrap();
        assert!(plist.contains("<string>/usr/local/bin/ccsync</string>"));
    }

    #[test]
    fn read_pid_roundtrips_through_pidfile() {
        let tmp = tempfile::tempdir().unwrap();
        with_config_dir(tmp.path(), || {
            assert_eq!(read_pid(), None);
            let path = paths::daemon_pidfile().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "4321\n").unwrap();
            assert_eq!(read_pid(), Some(4321));
        });
    }

    #[cfg(unix)]
    #[test]
    fn pid_is_running_false_for_absurd_pid() {
        // PID 0x7fff_fffe is implausibly high; kill(2) reports ESRCH.
        assert!(!pid_is_running(2_147_483_646));
    }

    #[cfg(unix)]
    #[test]
    fn start_refuses_when_disabled_and_writes_no_pidfile() {
        let tmp = tempfile::tempdir().unwrap();
        with_config_dir(tmp.path(), || {
            let config = Config::default(); // service.enabled == false
            start(&config).unwrap();
            assert!(!paths::daemon_pidfile().unwrap().exists());
        });
    }
}
