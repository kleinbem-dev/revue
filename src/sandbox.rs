//! Runs the provider CLIs and Semgrep with less than the daemon: they read untrusted pull
//! request content, so a prompt-injected child must not reach revue's own secrets.
//!
//! Every child loses revue's secrets from its environment. On Linux, `harden_process`
//! sets `PR_SET_DUMPABLE=0` on the daemon (restricting `/proc/<pid>/{environ,mem,fd}`
//! and ptrace to root), and Landlock hides the GitHub App key, configured secret files,
//! the database, and the other CLI's login while keeping `/proc` accessible so spawned
//! CLIs and their grandchildren can read `/proc/self/{exe,fd,status,maps}`.
//! `REVUE_CLI_SANDBOX` picks the mode: unset or `auto` (Landlock where the kernel has
//! it), `required` (fail without it) or `off`. `REVUE_SANDBOX_HIDE` adds colon-separated
//! paths to hide.

use anyhow::Result;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// The child about to run; decides which logins it keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Claude,
    Antigravity,
    Semgrep,
}

/// revue's own credentials: no child needs them.
const DAEMON_SECRETS: &[&str] = &[
    "GITHUB_APP_ID",
    "GITHUB_APP_PRIVATE_KEY",
    "GITHUB_APP_PRIVATE_KEY_FILE",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "FORGEJO_TOKEN",
    "REVUE_WEBHOOK_SECRET",
    "REVUE_WEBHOOK_SECRET_FILE",
    "REVUE_API_KEY",
    "REVUE_API_KEY_FILE",
    "DATABASE_URL",
    "OPENAI_API_KEY",
];
const CLAUDE_LOGIN: &[&str] = &[
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
];
const GEMINI_LOGIN: &[&str] = &["GEMINI_API_KEY", "GOOGLE_API_KEY"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Required,
    Off,
}

fn mode() -> Mode {
    let Ok(raw) = std::env::var("REVUE_CLI_SANDBOX") else {
        return Mode::Auto;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Mode::Auto,
        "off" => Mode::Off,
        "required" => Mode::Required,
        other => {
            // A typo in a security switch must not weaken it.
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    "Unknown REVUE_CLI_SANDBOX value '{other}' (expected auto, required or off); treating it as required."
                );
            });
            Mode::Required
        }
    }
}

/// Environment variables `tool` must not inherit.
fn stripped_env(tool: Tool) -> Vec<&'static str> {
    let mut vars = DAEMON_SECRETS.to_vec();
    match tool {
        Tool::Claude => vars.extend(GEMINI_LOGIN),
        Tool::Antigravity => vars.extend(CLAUDE_LOGIN),
        Tool::Semgrep => {
            vars.extend(CLAUDE_LOGIN);
            vars.extend(GEMINI_LOGIN);
        }
    }
    vars
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

fn claude_login_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        paths.push(PathBuf::from(dir));
    }
    if let Some(home) = home() {
        paths.push(home.join(".claude"));
        paths.push(home.join(".claude.json"));
    }
    paths
}

fn gemini_login_paths_for(home: Option<&Path>, xdg_config_home: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(h) = home {
        paths.push(h.join(".gemini"));
        // Only hide static ~/.config/{gemini,google}/api_key files when present (or their
        // parent subdir exists) so Landlock does not split ~/.config when unused.
        for rel in [".config/gemini/api_key", ".config/google/api_key"] {
            let candidate = h.join(rel);
            if candidate.exists() || candidate.parent().is_some_and(Path::exists) {
                paths.push(candidate);
            }
        }
    }
    if let Some(xdg) = xdg_config_home.filter(|p| p.is_absolute()) {
        for rel in ["gemini/api_key", "google/api_key"] {
            let candidate = xdg.join(rel);
            if candidate.exists() || candidate.parent().is_some_and(Path::exists) {
                paths.push(candidate);
            }
        }
    }
    paths
}

fn gemini_login_paths() -> Vec<PathBuf> {
    let h = home();
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    gemini_login_paths_for(h.as_deref(), xdg.as_deref())
}

static DATABASE_URL: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Records the database the daemon opened, so children can't read it even when it
/// came from `--database-url` rather than the environment.
pub fn set_database_url(url: &str) {
    let _ = DATABASE_URL.set(url.to_string());
}

static CONFIG_PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// Records the `--config` file the daemon loaded: it can hold forge tokens and the API key.
pub fn set_config_path(path: Option<&str>) {
    let _ = CONFIG_PATH.set(path.map(PathBuf::from));
}

static EXTRA_HIDDEN_PATHS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Records an additional secret file or directory (such as `--webhook-secret-file` or
/// `--api-key-file`) that Landlock must hide from confined children.
///
/// Stores both the configured path (anchored to `current_dir` if relative, so symlinks
/// are re-resolved on every child spawn if rotated) and its current canonical target.
pub fn add_hidden_path(path: impl AsRef<Path>) {
    let raw = path.as_ref();
    let configured = if raw.is_absolute() {
        raw.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(raw)
    } else {
        raw.to_path_buf()
    };
    let resolved = real_path(&configured);
    let mut paths = EXTRA_HIDDEN_PATHS
        .lock()
        .expect("sandbox hidden paths lock poisoned");
    if !paths.contains(&configured) {
        paths.push(configured);
    }
    if let Some(target) = resolved
        && !paths.contains(&target)
    {
        paths.push(target);
    }
}

/// Hardens the current process against same-UID `/proc/<pid>/{environ,mem,fd}` reads,
/// ptrace attachment, and core dumps.
///
/// On Linux, clears the dumpable flag (`PR_SET_DUMPABLE = 0`), which makes sensitive
/// `/proc/<pid>/*` entries root-owned even when Landlock is disabled or unavailable.
///
/// # Errors
/// Returns an OS error if `prctl(PR_SET_DUMPABLE, 0)` fails on Linux.
pub fn harden_process() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `prctl(PR_SET_DUMPABLE, 0, ...)` toggles a process-wide kernel flag
        // and takes no pointers.
        let rc = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

/// Config files a child must not read: the explicit one, else those revue would discover.
fn config_paths() -> Vec<PathBuf> {
    if let Some(Some(path)) = CONFIG_PATH.get() {
        return vec![path.clone()];
    }
    crate::config::RevueConfig::CANDIDATES
        .iter()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect()
}

/// The file SQLite opens for `url`, parsed the way sqlx parses it (percent-decoding
/// included); `None` for PostgreSQL and in-memory databases.
fn sqlite_file(url: &str) -> Option<PathBuf> {
    if !url.starts_with("sqlite:") {
        return None;
    }
    let options: sqlx::sqlite::SqliteConnectOptions = url.parse().ok()?;
    let path = options.get_filename();
    let name = path.to_string_lossy();
    (!name.is_empty() && !name.starts_with("file:sqlx-in-memory") && name != ":memory:")
        .then(|| path.to_path_buf())
}

/// Resolves `p` to a real path, also when its last components don't exist yet, so a
/// file created there later is still hidden.
fn real_path(p: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut cur = p;
    let base = loop {
        let probe = if cur.as_os_str().is_empty() {
            Path::new(".")
        } else {
            cur
        };
        if let Ok(real) = std::fs::canonicalize(probe) {
            break real;
        }
        missing.push(cur.file_name()?.to_os_string());
        cur = cur.parent()?;
    };
    Some(missing.iter().rev().fold(base, |acc, name| acc.join(name)))
}

/// Paths `tool` must not see. Missing ones are dropped later.
fn hidden_paths(tool: Tool) -> Vec<PathBuf> {
    let env_path = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let mut paths = Vec::new();
    for var in [
        "GITHUB_APP_PRIVATE_KEY_FILE",
        "REVUE_WEBHOOK_SECRET_FILE",
        "REVUE_API_KEY_FILE",
    ] {
        if let Some(key) = env_path(var) {
            paths.push(PathBuf::from(key));
        }
    }
    paths.extend(
        EXTRA_HIDDEN_PATHS
            .lock()
            .expect("sandbox hidden paths lock poisoned")
            .iter()
            .cloned(),
    );
    if let Some(key) = env_path("GITHUB_APP_PRIVATE_KEY").filter(|k| !k.contains("-----BEGIN")) {
        paths.push(PathBuf::from(key));
    }
    if let Some(dir) = env_path("REVUE_DATA_DIR") {
        paths.push(PathBuf::from(dir));
    }
    let db_url = DATABASE_URL
        .get()
        .cloned()
        .unwrap_or_else(crate::db::default_database_url);
    if let Some(db) = sqlite_file(&db_url) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = db.clone().into_os_string();
            name.push(suffix);
            paths.push(PathBuf::from(name));
        }
    }
    paths.extend(config_paths());
    if let Some(extra) = std::env::var_os("REVUE_SANDBOX_HIDE") {
        paths.extend(std::env::split_paths(&extra).filter(|p| !p.as_os_str().is_empty()));
    }
    match tool {
        Tool::Claude => paths.extend(gemini_login_paths()),
        Tool::Antigravity => paths.extend(claude_login_paths()),
        Tool::Semgrep => {
            paths.extend(claude_login_paths());
            paths.extend(gemini_login_paths());
        }
    }
    let mut real: Vec<PathBuf> = paths.iter().filter_map(|p| real_path(p)).collect();
    real.sort();
    real.dedup();
    real
}

/// Everything under `root` except `hidden`, as the fewest whole subtrees. Directories on
/// the way to a hidden path are split into their entries, so a file created there later
/// stays out of reach too. Symlinks are skipped: their targets are covered where they live.
pub fn allowed_paths(root: &Path, hidden: &[PathBuf]) -> Vec<PathBuf> {
    fn walk(dir: &Path, hidden: &[PathBuf], out: &mut Vec<PathBuf>) {
        if hidden.iter().any(|h| h == dir) {
            return;
        }
        if !hidden.iter().any(|h| h.starts_with(dir)) {
            out.push(dir.to_path_buf());
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| !t.is_symlink()) {
                walk(&entry.path(), hidden, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, hidden, &mut out);
    out
}

/// Strips revue's secrets from `cmd`'s environment and, per `REVUE_CLI_SANDBOX`, confines
/// it with Landlock so it can't read [`hidden_paths`] or trace the daemon.
///
/// # Errors
/// Fails in `required` mode when Landlock is unavailable or the ruleset can't be built.
pub fn confine(cmd: &mut Command, tool: Tool) -> Result<()> {
    for var in stripped_env(tool) {
        cmd.env_remove(var);
    }
    let mode = mode();
    if mode == Mode::Off {
        return Ok(());
    }
    match landlock::confine(cmd, &hidden_paths(tool)) {
        Ok(true) => Ok(()),
        Ok(false) if mode == Mode::Required => Err(anyhow::anyhow!(
            "REVUE_CLI_SANDBOX=required, but this kernel has no Landlock"
        )),
        Ok(false) => {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    "Landlock is unavailable: provider CLIs can read revue's key and database. Set REVUE_CLI_SANDBOX=required to refuse running them."
                );
            });
            Ok(())
        }
        Err(e) if mode == Mode::Required => Err(e),
        Err(e) => {
            tracing::warn!("Could not sandbox {:?}, running it unconfined: {}", tool, e);
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
mod landlock {
    use anyhow::Result;
    use landlock::{
        ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, path_beneath_rules,
    };
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::path::{Path, PathBuf};
    use tokio::process::Command;

    /// Returns `false` when the kernel has no Landlock and `cmd` runs unconfined.
    ///
    /// `/proc` remains allowed as a subtree because Landlock is an inode/path allowlist
    /// that cannot match future child/grandchild PIDs; splitting `/proc` denies
    /// `/proc/self/{status,maps}` to spawned CLIs and their subprocesses. Daemon secrets
    /// are protected instead by keeping them off the command line (env vars or hidden
    /// `*-file` paths) and blocking `/proc/<pid>/environ` via both `PR_SET_DUMPABLE=0`
    /// and Landlock's cross-domain ptrace restriction.
    pub fn confine(cmd: &mut Command, hidden: &[PathBuf]) -> Result<bool> {
        let access = AccessFs::from_all(ABI::V5);
        let allowed = super::allowed_paths(Path::new("/"), hidden);
        let ruleset = Ruleset::default()
            .handle_access(access)?
            .create()?
            .add_rules(path_beneath_rules(&allowed, access))?;
        let fd: Option<OwnedFd> = ruleset.into();
        let Some(fd) = fd else {
            return Ok(false);
        };
        // SAFETY: the closure runs between fork and exec, so it only makes the two
        // async-signal-safe syscalls and allocates nothing. The ruleset fd lives in the
        // closure, owned by `cmd`, until after the spawn.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::syscall(libc::SYS_landlock_restrict_self, fd.as_raw_fd(), 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(true)
    }
}

#[cfg(not(target_os = "linux"))]
mod landlock {
    use anyhow::Result;
    use std::path::PathBuf;
    use tokio::process::Command;

    pub fn confine(_cmd: &mut Command, _hidden: &[PathBuf]) -> Result<bool> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_only_the_named_paths() {
        let dir = crate::providers::cli::EmptyDir::new("revue-sandbox-walk").unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("a/secret")).unwrap();
        std::fs::create_dir_all(root.join("a/open")).unwrap();
        std::fs::write(root.join("a/key.pem"), "k").unwrap();
        std::fs::write(root.join("a/notes"), "n").unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();

        let mut got = allowed_paths(&root, &[root.join("a/secret"), root.join("a/key.pem")]);
        got.sort();
        assert_eq!(
            got,
            vec![root.join("a/notes"), root.join("a/open"), root.join("b")]
        );
        assert_eq!(allowed_paths(&root, &[]), vec![root.clone()]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn landlock_hides_a_path_created_after_the_spawn() {
        let dir = crate::providers::cli::EmptyDir::new("revue-sandbox-late").unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let late = root.join("late.db-wal");
        std::fs::write(root.join("other"), "fine").unwrap();
        let hidden = [std::fs::canonicalize(&root).unwrap().join("late.db-wal")];
        let script = format!("sleep 0.3; cat '{}' && echo LEAKED; true", late.display());
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        if !landlock::confine(&mut cmd, &hidden).unwrap() {
            return;
        }
        let child = cmd.stdout(std::process::Stdio::piped()).spawn().unwrap();
        std::fs::write(&late, "SECRET").unwrap();
        let out = child.wait_with_output().await.unwrap();
        assert!(!String::from_utf8_lossy(&out.stdout).contains("SECRET"));
    }

    #[test]
    fn parses_sqlite_urls_like_sqlx() {
        assert_eq!(
            sqlite_file("sqlite:///var/lib/revue/revue.db?mode=rwc"),
            Some(PathBuf::from("/var/lib/revue/revue.db"))
        );
        assert_eq!(
            sqlite_file("sqlite:///srv/revue%20data.db?mode=rwc"),
            Some(PathBuf::from("/srv/revue data.db"))
        );
        assert_eq!(sqlite_file("sqlite::memory:"), None);
        assert_eq!(sqlite_file("sqlite://?mode=memory"), None);
        assert_eq!(sqlite_file("postgres://u:p@h/db"), None);
    }

    #[test]
    fn missing_paths_resolve_through_their_nearest_existing_ancestor() {
        let dir = crate::providers::cli::EmptyDir::new("revue-sandbox-real").unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(
            real_path(&root.join("a/b/key.pem")),
            Some(root.join("a/b/key.pem"))
        );
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(
            real_path(Path::new("not-there.db-wal")),
            Some(cwd.join("not-there.db-wal"))
        );
    }

    #[test]
    fn children_lose_revue_secrets_and_the_other_login() {
        let claude = stripped_env(Tool::Claude);
        assert!(claude.contains(&"GITHUB_APP_PRIVATE_KEY_FILE"));
        assert!(claude.contains(&"GEMINI_API_KEY"));
        assert!(!claude.contains(&"CLAUDE_CODE_OAUTH_TOKEN"));
        let agy = stripped_env(Tool::Antigravity);
        assert!(agy.contains(&"CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(!agy.contains(&"GEMINI_API_KEY"));
        let semgrep = stripped_env(Tool::Semgrep);
        assert!(
            semgrep.contains(&"CLAUDE_CODE_OAUTH_TOKEN") && semgrep.contains(&"GEMINI_API_KEY")
        );

        // Controlled HOME/XDG test: works even when host HOME is unset.
        assert!(gemini_login_paths_for(None, None).is_empty());

        let dir = crate::providers::cli::EmptyDir::new("revue-gemini-paths").unwrap();
        let fake_home = dir.path().join("home");
        let fake_xdg = dir.path().join("xdg");
        std::fs::create_dir_all(&fake_home).unwrap();
        // When ~/.config/gemini does not exist, only ~/.gemini is hidden (no unnecessary ~/.config split).
        let minimal = gemini_login_paths_for(Some(&fake_home), Some(&fake_xdg));
        assert_eq!(minimal, vec![fake_home.join(".gemini")]);

        std::fs::create_dir_all(fake_home.join(".config/gemini")).unwrap();
        std::fs::write(fake_home.join(".config/gemini/api_key"), "k").unwrap();
        std::fs::create_dir_all(fake_home.join(".config/google")).unwrap();
        std::fs::write(fake_home.join(".config/google/api_key"), "k").unwrap();
        std::fs::create_dir_all(fake_xdg.join("gemini")).unwrap();
        std::fs::write(fake_xdg.join("gemini/api_key"), "k").unwrap();

        let paths = gemini_login_paths_for(Some(&fake_home), Some(&fake_xdg));
        assert!(paths.contains(&fake_home.join(".gemini")));
        assert!(paths.contains(&fake_home.join(".config/gemini/api_key")));
        assert!(paths.contains(&fake_home.join(".config/google/api_key")));
        assert!(paths.contains(&fake_xdg.join("gemini/api_key")));
    }

    /// Runs `sh -c script` under Landlock hiding `hidden`; `None` if the kernel lacks it.
    #[cfg(target_os = "linux")]
    async fn sandboxed_sh(script: &str, hidden: &[PathBuf]) -> Option<std::process::Output> {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        if !landlock::confine(&mut cmd, hidden).unwrap() {
            eprintln!("skipping: no Landlock on this kernel");
            return None;
        }
        Some(cmd.output().await.unwrap())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn landlock_hides_the_key_but_not_its_neighbours() {
        let dir = crate::providers::cli::EmptyDir::new("revue-sandbox-ll").unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let key = root.join("key.pem");
        let other = root.join("other");
        std::fs::write(&key, "SECRET").unwrap();
        std::fs::write(&other, "fine").unwrap();

        let script = format!(
            "cat '{}'; echo; cat '{}' && echo LEAKED; true",
            other.display(),
            key.display()
        );
        let Some(out) = sandboxed_sh(&script, std::slice::from_ref(&key)).await else {
            return;
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("fine"), "{stdout}");
        assert!(
            !stdout.contains("SECRET") && !stdout.contains("LEAKED"),
            "{stdout}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn landlock_child_cannot_read_the_daemon_environment() {
        let script = format!(
            "cat /proc/{}/environ >/dev/null 2>&1 && echo LEAKED; true",
            std::process::id()
        );
        // Control: without Landlock the same uid can read it (Yama doesn't stop this).
        let unconfined = Command::new("sh")
            .args(["-c", &script])
            .output()
            .await
            .unwrap();
        if !String::from_utf8_lossy(&unconfined.stdout).contains("LEAKED") {
            eprintln!("skipping: this host already hides /proc/<pid>/environ");
            return;
        }
        let Some(out) = sandboxed_sh(&script, &[]).await else {
            return;
        };
        assert!(!String::from_utf8_lossy(&out.stdout).contains("LEAKED"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn landlock_allows_proc_self_for_child_and_grandchild() {
        let dir = crate::providers::cli::EmptyDir::new("revue-sandbox-proc").unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let secret = root.join("webhook-secret");
        std::fs::write(&secret, "TOPSECRET").unwrap();

        let script = format!(
            "echo SECRET:$(cat '{}' >/dev/null 2>&1 && echo LEAKED || echo DENIED); \
             echo CHILD_EXE:$(readlink /proc/self/exe >/dev/null 2>&1 && echo OK || echo FAIL); \
             echo CHILD_STATUS:$(cat /proc/self/status >/dev/null 2>&1 && echo OK || echo FAIL); \
             echo CHILD_FD:$(test -d /proc/self/fd && echo OK || echo FAIL); \
             sh -c 'echo GRANDCHILD_EXE:$(readlink /proc/self/exe >/dev/null 2>&1 && echo OK || echo FAIL); \
                    echo GRANDCHILD_STATUS:$(cat /proc/self/status >/dev/null 2>&1 && echo OK || echo FAIL); \
                    echo GRANDCHILD_MAPS:$(cat /proc/self/maps >/dev/null 2>&1 && echo OK || echo FAIL); \
                    echo GRANDCHILD_FD:$(test -d /proc/self/fd && echo OK || echo FAIL)'",
            secret.display()
        );
        let Some(out) = sandboxed_sh(&script, std::slice::from_ref(&secret)).await else {
            return;
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("SECRET:DENIED"), "{stdout}");
        assert!(stdout.contains("CHILD_EXE:OK"), "{stdout}");
        assert!(stdout.contains("CHILD_STATUS:OK"), "{stdout}");
        assert!(stdout.contains("CHILD_FD:OK"), "{stdout}");
        assert!(stdout.contains("GRANDCHILD_EXE:OK"), "{stdout}");
        assert!(stdout.contains("GRANDCHILD_STATUS:OK"), "{stdout}");
        assert!(stdout.contains("GRANDCHILD_MAPS:OK"), "{stdout}");
        assert!(stdout.contains("GRANDCHILD_FD:OK"), "{stdout}");
    }

    #[test]
    fn add_hidden_path_registers_secret_files_and_tracks_symlink_rotation() {
        let dir = crate::providers::cli::EmptyDir::new("revue-sandbox-extra").unwrap();
        let target_a = dir.path().join("api-key-a");
        let target_b = dir.path().join("api-key-b");
        std::fs::write(&target_a, "secret-a").unwrap();
        std::fs::write(&target_b, "secret-b").unwrap();
        let canonical_a = std::fs::canonicalize(&target_a).unwrap();
        let canonical_b = std::fs::canonicalize(&target_b).unwrap();

        let link = dir.path().join("api-key-link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target_a, &link).unwrap();
        #[cfg(not(unix))]
        std::fs::copy(&target_a, &link).unwrap();

        add_hidden_path(&link);
        let paths_before = hidden_paths(Tool::Claude);
        assert!(
            paths_before.contains(&canonical_a),
            "expected {canonical_a:?} in {paths_before:?}"
        );

        #[cfg(unix)]
        {
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&target_b, &link).unwrap();
            let paths_after = hidden_paths(Tool::Claude);
            assert!(
                paths_after.contains(&canonical_a) && paths_after.contains(&canonical_b),
                "expected both {canonical_a:?} and {canonical_b:?} in {paths_after:?}"
            );
        }

        let configured = if link.is_absolute() {
            link.clone()
        } else {
            std::env::current_dir().unwrap().join(&link)
        };
        EXTRA_HIDDEN_PATHS
            .lock()
            .unwrap()
            .retain(|p| p != &configured && p != &canonical_a && p != &canonical_b);
    }
}
