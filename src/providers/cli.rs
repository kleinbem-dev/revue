//! Running provider CLIs (claude, antigravity) as child processes.

use anyhow::{Result, anyhow};
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Linux rejects a single argv string above 128 KiB (MAX_ARG_STRLEN) with E2BIG.
pub const MAX_ARG_BYTES: usize = 128 * 1024 - 1;

const DEFAULT_TIMEOUT_SECS: u64 = 600;

/// How long one CLI call may run before it is killed (`REVUE_CLI_TIMEOUT_SECS`).
pub fn cli_timeout() -> Duration {
    let secs = std::env::var("REVUE_CLI_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// Resolves `bin` against `std::env::current_dir()` and `PATH` before child `current_dir` changes.
pub fn resolve_program(bin: &str) -> PathBuf {
    let cwd = std::env::current_dir().ok();
    let path_var = std::env::var_os("PATH");
    resolve_program_with(bin, cwd.as_deref(), path_var.as_deref())
}

fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        const X_OK: std::ffi::c_int = 1;
        unsafe extern "C" {
            fn access(pathname: *const std::ffi::c_char, mode: std::ffi::c_int) -> std::ffi::c_int;
        }
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c_path` is a NUL-terminated C string obtained from `CString::new`.
        unsafe { access(c_path.as_ptr(), X_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "exe" | "com" | "bat" | "cmd"
            )
        })
    }
}

fn resolve_program_with(
    bin: &str,
    cwd: Option<&std::path::Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> PathBuf {
    let path = PathBuf::from(bin);
    if path.is_absolute() {
        return path;
    }
    if path.components().count() > 1 {
        return match cwd {
            Some(cwd) => cwd.join(path),
            None => path,
        };
    }
    if let Some(path_var) = path_var {
        for dir in std::env::split_paths(path_var) {
            let candidate_dir = if dir.as_os_str().is_empty() || dir.is_relative() {
                match cwd {
                    Some(cwd) => {
                        if dir.as_os_str().is_empty() {
                            cwd.to_path_buf()
                        } else {
                            cwd.join(&dir)
                        }
                    }
                    None => continue,
                }
            } else {
                dir
            };
            #[cfg(windows)]
            {
                let pathext = std::env::var_os("PATHEXT")
                    .unwrap_or_else(|| std::ffi::OsString::from(".COM;.EXE;.BAT;.CMD"));
                let pathext_str = pathext.to_string_lossy();
                let exts: Vec<&str> = pathext_str.split(';').filter(|e| !e.is_empty()).collect();
                let bin_lower = bin.to_ascii_lowercase();
                if exts
                    .iter()
                    .any(|e| bin_lower.ends_with(&e.to_ascii_lowercase()))
                {
                    let candidate = candidate_dir.join(&path);
                    if is_executable_file(&candidate) {
                        return candidate;
                    }
                } else {
                    for ext in &exts {
                        let ext_candidate = candidate_dir.join(format!("{bin}{ext}"));
                        if is_executable_file(&ext_candidate) {
                            return ext_candidate;
                        }
                    }
                }
                continue;
            }
            #[cfg(not(windows))]
            {
                let candidate = candidate_dir.join(&path);
                if is_executable_file(&candidate) {
                    return candidate;
                }
            }
        }
    }
    path
}

const CHECKOUT_MARKERS: &[&str] = &[
    ".git",
    ".jj",
    "AGENTS.md",
    "CLAUDE.md",
    "CLAUDE.local.md",
    "GEMINI.md",
];
// Global CLI config lives in $HOME/.claude and $HOME/.agents, which would
// otherwise flag a temp dir under $HOME (e.g. Windows %USERPROFILE%\AppData\Local\Temp).
const USER_CONFIG_MARKERS: &[&str] = &[".agents", ".claude"];

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let raw = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let raw = std::env::var_os("HOME");
    raw.filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn is_inside_checkout(dir: &std::path::Path) -> bool {
    is_inside_checkout_with_home(dir, home_dir().as_deref())
}

fn is_inside_checkout_with_home(dir: &std::path::Path, home: Option<&std::path::Path>) -> bool {
    let resolved = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let resolved_home = home.map(|h| h.canonicalize().unwrap_or_else(|_| h.to_path_buf()));
    resolved.ancestors().any(|ancestor| {
        let is_home = resolved_home.as_deref() == Some(ancestor);
        CHECKOUT_MARKERS.iter().any(|m| ancestor.join(m).exists())
            || (!is_home
                && USER_CONFIG_MARKERS
                    .iter()
                    .any(|m| ancestor.join(m).exists()))
    })
}

/// An empty directory, removed on drop, so a CLI finds no project files or settings.
pub struct EmptyDir(PathBuf);

impl EmptyDir {
    pub fn new(prefix: &str) -> Result<Self> {
        let mut fallbacks = Vec::new();
        if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
            let path = PathBuf::from(runtime_dir);
            if path.is_absolute() {
                fallbacks.push(path);
            }
        }
        #[cfg(unix)]
        fallbacks.push(PathBuf::from("/tmp"));
        Self::new_isolated(prefix, &std::env::temp_dir(), &fallbacks)
    }

    fn new_isolated(
        prefix: &str,
        temp_dir: &std::path::Path,
        fallbacks: &[PathBuf],
    ) -> Result<Self> {
        if !is_inside_checkout(temp_dir) {
            return Self::new_in(prefix, temp_dir);
        }
        for candidate in fallbacks {
            if candidate.is_absolute()
                && candidate.is_dir()
                && !is_inside_checkout(candidate)
                && let Ok(dir) = Self::new_in(prefix, candidate)
            {
                return Ok(dir);
            }
        }
        Err(anyhow!(
            "Refusing to create isolated directory inside a checkout ({}); set TMPDIR outside any repository",
            temp_dir.display()
        ))
    }

    fn new_in(prefix: &str, base: &std::path::Path) -> Result<Self> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = base.join(format!(
            "{}-{}-{}-{}",
            prefix,
            std::process::id(),
            nanos,
            seq
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&path)
            .map_err(|e| anyhow!("Failed to create {}: {}", path.display(), e))?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for EmptyDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `cmd`, writes `stdin` to it if given, and kills it once `timeout` passes.
pub async fn run(
    mut cmd: Command,
    stdin: Option<&str>,
    timeout: Duration,
    what: &str,
) -> Result<Output> {
    cmd.kill_on_drop(true)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow!("Failed to spawn {}: {}", what, e))?;

    let input = stdin.map(str::to_owned);
    let mut pipe = child.stdin.take();
    let feed = async move {
        if let (Some(pipe), Some(input)) = (pipe.as_mut(), input) {
            // A CLI that exits early closes the pipe; its exit status reports that.
            let _ = pipe.write_all(input.as_bytes()).await;
        }
        drop(pipe);
    };

    let run = async {
        let (_, output) = tokio::join!(feed, child.wait_with_output());
        output
    };

    match tokio::time::timeout(timeout, run).await {
        Ok(output) => output.map_err(|e| anyhow!("{} failed: {}", what, e)),
        Err(_) => Err(anyhow!(
            "{} timed out after {}s and was killed",
            what,
            timeout.as_secs()
        )),
    }
}

/// What a failed CLI printed, from both streams: `claude -p` and the antigravity CLI
/// report the reason on stdout and use stderr for unrelated warnings.
pub fn failure_detail(stdout: &str, stderr: &str) -> String {
    const MAX_CHARS: usize = 600;
    let tail = |s: &str| {
        let s = s.trim();
        let skip = s.chars().count().saturating_sub(MAX_CHARS);
        let cut = s.char_indices().nth(skip).map_or(s.len(), |(i, _)| i);
        if skip > 0 {
            format!("...{}", &s[cut..])
        } else {
            s.to_string()
        }
    };
    match (tail(stdout), tail(stderr)) {
        (out, err) if out.is_empty() && err.is_empty() => "no output".to_string(),
        (out, err) if err.is_empty() => format!("stdout: {out}"),
        (out, err) if out.is_empty() => format!("stderr: {err}"),
        (out, err) => format!("stdout: {out} | stderr: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn passes_stdin_through() {
        let out = run(
            Command::new("cat"),
            Some("hello"),
            Duration::from_secs(10),
            "cat",
        )
        .await
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hello");
    }

    #[tokio::test]
    async fn kills_a_hung_cli() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let started = std::time::Instant::now();
        let err = run(cmd, None, Duration::from_millis(200), "sleep")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn resolves_relative_program_paths_only() {
        assert_eq!(
            resolve_program_with("nonexistent-revue-program-xyz", None, None),
            PathBuf::from("nonexistent-revue-program-xyz")
        );
        // temp_dir() is absolute on every platform, unlike a literal "/usr/bin".
        let abs = std::env::temp_dir().join("claude");
        assert_eq!(resolve_program(abs.to_str().unwrap()), abs);
        let rel = resolve_program("./bin/claude");
        assert!(rel.is_absolute());
        assert!(rel.ends_with("bin/claude"));
    }

    #[cfg(unix)]
    #[test]
    fn resolves_bare_program_via_relative_path_entry() {
        use std::os::unix::fs::PermissionsExt;

        let root = EmptyDir::new("revue-path-test").unwrap();
        let tools_dir = root.path().join("tools");
        let later_dir = root.path().join("later");
        std::fs::create_dir_all(&tools_dir).unwrap();
        std::fs::create_dir_all(&later_dir).unwrap();

        let first_bin = tools_dir.join("antigravity-cli");
        let second_bin = later_dir.join("antigravity-cli");
        std::fs::write(&first_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(&second_bin, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&first_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&second_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path_var = std::env::join_paths([PathBuf::from("tools"), later_dir]).unwrap();
        let resolved = resolve_program_with(
            "antigravity-cli",
            Some(root.path()),
            Some(path_var.as_os_str()),
        );
        assert_eq!(resolved, first_bin);
    }

    #[test]
    fn empty_dir_avoids_temp_base_inside_checkout() {
        let outer = EmptyDir::new("revue-isolation-test").unwrap();
        let fake_repo = outer.path().join("fake-repo");
        let repo_tmp = fake_repo.join(".tmp");
        let missing_fallback = outer.path().join("does-not-exist");
        let safe_fallback = outer.path().join("safe-tmp");
        std::fs::create_dir_all(fake_repo.join(".git")).unwrap();
        std::fs::write(fake_repo.join("AGENTS.md"), "# rules\n").unwrap();
        std::fs::create_dir_all(&repo_tmp).unwrap();
        std::fs::create_dir_all(&safe_fallback).unwrap();

        let dir = EmptyDir::new_isolated(
            "revue-test",
            &repo_tmp,
            &[missing_fallback, safe_fallback.clone()],
        )
        .expect("should fall back outside the fake repository");
        assert!(dir.path().starts_with(&safe_fallback));
        assert!(!dir.path().starts_with(&fake_repo));

        let err = EmptyDir::new_isolated("revue-test", &repo_tmp, &[])
            .err()
            .expect("should reject checkout temp_dir without fallbacks")
            .to_string();
        assert!(err.contains("inside a checkout"), "{err}");
    }

    #[test]
    fn user_config_markers_in_home_do_not_block_temp_dir() {
        let outer = EmptyDir::new("revue-home-test").unwrap();
        let fake_home = outer.path().join("home");
        let home_tmp = fake_home.join("AppData/Local/Temp");
        let nested_project = fake_home.join("project");
        let nested_tmp = nested_project.join("tmp");
        std::fs::create_dir_all(fake_home.join(".claude")).unwrap();
        std::fs::create_dir_all(fake_home.join(".agents")).unwrap();
        std::fs::create_dir_all(&home_tmp).unwrap();
        std::fs::create_dir_all(nested_project.join(".claude")).unwrap();
        std::fs::create_dir_all(&nested_tmp).unwrap();

        assert!(!is_inside_checkout_with_home(&home_tmp, Some(&fake_home)));
        assert!(is_inside_checkout_with_home(&nested_tmp, Some(&fake_home)));
    }

    #[test]
    fn empty_dir_is_removed_on_drop() {
        let dir = EmptyDir::new("revue-test").unwrap();
        let path = dir.path().to_path_buf();
        assert!(path.is_dir());
        drop(dir);
        assert!(!path.exists());
    }
}
