//! SSH tunneling via the system `ssh` binary.
//!
//! Rather than embed an SSH stack, we shell out to OpenSSH (present on macOS,
//! Linux, and modern Windows) and set up a local port-forward
//! (`ssh -N -T -L 127.0.0.1:<local>:<dbhost>:<dbport> -- user@sshhost`). The DB
//! pool then connects to the local endpoint. The child process is owned by the
//! returned `Tunnel`; dropping it (on disconnect) kills the forward.
//!
//! Auth:
//! - key:      `-i <key_path>`; an optional passphrase is fed via `SSH_ASKPASS`.
//! - password: fed via `SSH_ASKPASS` (from `$RDB_SSH_PW`, never written to disk).
//! - neither:  relies on `ssh-agent` / `~/.ssh/config` (agent or default key).
//!
//! Platform `SSH_ASKPASS` helpers:
//! - Unix (macOS / Linux): a mode-`0700` temp `/bin/sh` script that prints
//!   `$RDB_SSH_PW` (avoids spawning a second GUI binary or bouncing the Dock).
//! - Windows: re-execs the application's own `.exe` with `RDB_SSH_ASKPASS_MODE=1`
//!   so `maybe_run_askpass()` runs before Tauri initializes and writes
//!   `$RDB_SSH_PW\n` directly to the inherited stdout pipe. Win32-OpenSSH calls
//!   `CreateProcess`, which rejects `.bat`/`.cmd` scripts directly (`error:193`),
//!   so a native executable avoids script-wrapper and shell-escaping bugs.

use crate::error::{AppError, AppResult};
use crate::model::SshConfig;
use parking_lot::Mutex;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Set to `"1"` on child `ssh` processes on Windows so re-executing the app
/// binary as `SSH_ASKPASS` prints [`ASKPASS_SECRET_ENV`] and exits immediately.
pub const ASKPASS_MODE_ENV: &str = "RDB_SSH_ASKPASS_MODE";
/// Environment variable carrying the SSH password or private-key passphrase for
/// the `SSH_ASKPASS` helper (kept in process memory, never written to disk).
pub const ASKPASS_SECRET_ENV: &str = "RDB_SSH_PW";

/// Marked `true` when the hosting executable calls [`maybe_run_askpass`] at the
/// start of `main()`. Guards against recursively spawning a test runner or
/// embedding binary that never wired up the askpass fast-exit hook.
static SELF_ASKPASS_READY: AtomicBool = AtomicBool::new(false);

/// Call as the very first line of `main()` before initializing Tauri or any
/// event loop. When the binary is invoked by OpenSSH as `SSH_ASKPASS`
/// (`RDB_SSH_ASKPASS_MODE=1`), prints the secret from `RDB_SSH_PW` followed by
/// `\n` and returns `true` so `main()` exits immediately with code 0. Exits
/// with code 1 if the prompt is a host-key confirmation or the secret is unset.
pub fn maybe_run_askpass() -> bool {
    let mode = std::env::var_os(ASKPASS_MODE_ENV);
    let secret = std::env::var_os(ASKPASS_SECRET_ENV);
    let prompt = std::env::args().nth(1);
    let mut stdout = std::io::stdout().lock();
    match run_askpass_with(mode.as_deref(), secret.as_deref(), prompt.as_deref(), &mut stdout) {
        None => {
            SELF_ASKPASS_READY.store(true, Ordering::Relaxed);
            false
        }
        Some(true) => true,
        Some(false) => std::process::exit(1),
    }
}

fn is_host_key_prompt(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    lower.contains("(yes/no") || lower.contains("continue connecting")
}

fn run_askpass_with(
    mode: Option<&OsStr>,
    secret: Option<&OsStr>,
    prompt: Option<&str>,
    out: &mut impl Write,
) -> Option<bool> {
    if mode != Some(OsStr::new("1")) {
        return None;
    }
    if prompt.is_some_and(is_host_key_prompt) {
        return Some(false);
    }
    let Some(pw) = secret.and_then(OsStr::to_str) else {
        return Some(false);
    };
    // Use LF only (never CRLF) so neither Win32-OpenSSH nor MSYS2/Unix OpenSSH
    // ever leaves a trailing `\r` on the password.
    let ok = out.write_all(pw.as_bytes()).is_ok()
        && out.write_all(b"\n").is_ok()
        && out.flush().is_ok();
    Some(ok)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn normalize_windows_exe_path(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn resolve_self_askpass_exe(ready: bool, exe: std::io::Result<PathBuf>) -> AppResult<PathBuf> {
    if !ready {
        return Err(AppError::msg(
            "SSH password / key-passphrase auth requires the application binary askpass entry point",
        ));
    }
    exe.map(normalize_windows_exe_path)
        .map_err(|e| AppError::msg(format!("failed to locate askpass helper executable: {e}")))
}

fn find_ssh_binary() -> PathBuf {
    let mut extra_dirs: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        if let Some(root) = std::env::var_os("SystemRoot") {
            extra_dirs.push(PathBuf::from(root).join(r"System32\OpenSSH"));
        }
        extra_dirs.push(PathBuf::from(r"C:\Windows\System32\OpenSSH"));
        extra_dirs.push(PathBuf::from(r"C:\Program Files\OpenSSH"));
        extra_dirs.push(PathBuf::from(r"C:\Program Files\Git\usr\bin"));
    }
    #[cfg(not(windows))]
    {
        extra_dirs.push(PathBuf::from("/usr/bin"));
        extra_dirs.push(PathBuf::from("/opt/homebrew/bin"));
        extra_dirs.push(PathBuf::from("/usr/local/bin"));
    }
    find_ssh_binary_in(std::env::var_os("PATH").as_deref(), &extra_dirs)
}

fn find_ssh_binary_in(path_env: Option<&OsStr>, extra_dirs: &[PathBuf]) -> PathBuf {
    let file = format!("ssh{}", std::env::consts::EXE_SUFFIX);
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(&file);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    for dir in extra_dirs {
        let candidate = dir.join(&file);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("ssh")
}

fn expand_tilde_with(path: &str, home: Option<&Path>) -> PathBuf {
    if path == "~" {
        return home.map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        if let Some(h) = home {
            return h.join(rest);
        }
    }
    PathBuf::from(path)
}

fn format_forward_spec(local_host: &str, local_port: u16, db_host: &str, db_port: u16) -> String {
    if db_host.contains(':') && !db_host.starts_with('[') {
        format!("{local_host}:{local_port}:[{db_host}]:{db_port}")
    } else {
        format!("{local_host}:{local_port}:{db_host}:{db_port}")
    }
}

fn build_ssh_args(
    ssh: &SshConfig,
    local_host: &str,
    local_port: u16,
    db_host: &str,
    db_port: u16,
    prefer_password_auth: bool,
    home: Option<&Path>,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-N".into(), // no remote command, just forward
        "-T".into(), // no pseudo-tty
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
        "-o".into(),
        "ServerAliveInterval=30".into(),
        "-o".into(),
        "NumberOfPasswordPrompts=1".into(),
        "-L".into(),
        format_forward_spec(local_host, local_port, db_host, db_port).into(),
        "-p".into(),
        ssh.port.to_string().into(),
    ];

    let auth = ssh.auth.as_deref().unwrap_or("").trim();
    if auth == "key" {
        if let Some(kp) = ssh.key_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            args.push("-i".into());
            args.push(expand_tilde_with(kp, home).into_os_string());
            args.push("-o".into());
            args.push("IdentitiesOnly=yes".into());
        }
    }

    if prefer_password_auth {
        args.push("-o".into());
        args.push("PreferredAuthentications=password,keyboard-interactive".into());
    }

    // All `-o` options must precede `--` and `user@host`: OpenSSH stops option
    // parsing at the destination and treats trailing tokens as a remote command.
    args.push("--".into());
    args.push(format!("{}@{}", ssh.username.trim(), ssh.host.trim()).into());
    args
}

pub struct Tunnel {
    child: Mutex<Option<Child>>,
    cleanup: Vec<PathBuf>,
    pub local_host: String,
    pub local_port: u16,
}

impl Tunnel {
    fn shutdown(&self) {
        if let Some(mut c) = self.child.lock().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        for p in &self.cleanup {
            let _ = std::fs::remove_file(p);
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Temp files created while setting up a tunnel. Owns cleanup until the
/// `Tunnel` takes over; if `open()` errors out before the tunnel exists
/// (e.g. `ssh` fails to spawn), dropping this removes the files instead of
/// leaking them into the OS temp dir on every failed attempt.
struct TempFiles(Vec<PathBuf>);

impl TempFiles {
    fn take(mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.0)
    }
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Pick a free loopback port by binding to :0 and immediately releasing it.
/// There's a small race before `ssh` rebinds it, but it's tolerable for a
/// desktop app establishing one tunnel at a time.
fn free_local_port() -> AppResult<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| AppError::msg(format!("could not reserve local port: {e}")))?;
    Ok(listener
        .local_addr()
        .map_err(|e| AppError::msg(e.to_string()))?
        .port())
}

/// Open an SSH tunnel forwarding a fresh local port to `db_host:db_port` as
/// seen from the SSH server. `secret` is the SSH password or key passphrase.
pub async fn open(
    ssh: &SshConfig,
    db_host: &str,
    db_port: u16,
    secret: Option<&str>,
) -> AppResult<Tunnel> {
    if ssh.host.trim().is_empty() {
        return Err(AppError::msg("SSH host is required"));
    }
    if ssh.username.trim().is_empty() {
        return Err(AppError::msg("SSH username is required"));
    }
    if ssh.port == 0 {
        return Err(AppError::msg("SSH port must be between 1 and 65535"));
    }
    let db_host = db_host.trim();
    if db_host.is_empty() {
        return Err(AppError::msg("target host is required for SSH tunnel"));
    }
    if db_port == 0 {
        return Err(AppError::msg("target port is required for SSH tunnel"));
    }

    let local_port = free_local_port()?;
    let local_host = "127.0.0.1".to_string();

    let auth = ssh.auth.as_deref().unwrap_or("").trim();
    let secret = secret.filter(|s| !s.is_empty());
    let needs_secret = auth == "password" || (auth == "key" && secret.is_some());
    let home = dirs::home_dir();

    let mut cmd = Command::new(find_ssh_binary());
    cmd.args(build_ssh_args(
        ssh,
        &local_host,
        local_port,
        db_host,
        db_port,
        auth == "password",
        home.as_deref(),
    ));

    // Avoid flashing a console window on Windows and ensure OpenSSH has no
    // attached console handle so `SSH_ASKPASS` also triggers on older Win10
    // builds predating `SSH_ASKPASS_REQUIRE`.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    // Temp files we must clean up (Unix askpass script + captured stderr).
    let mut cleanup = TempFiles(Vec::new());

    // Feed password / passphrase non-interactively via SSH_ASKPASS.
    if needs_secret {
        let pw = secret.unwrap_or("");
        #[cfg(windows)]
        {
            let askpass = resolve_self_askpass_exe(
                SELF_ASKPASS_READY.load(Ordering::Relaxed),
                std::env::current_exe(),
            )?;
            cmd.env(ASKPASS_MODE_ENV, "1")
                .env(ASKPASS_SECRET_ENV, pw)
                .env("SSH_ASKPASS", &askpass)
                .env("SSH_ASKPASS_REQUIRE", "force")
                // OpenSSH builds check DISPLAY before invoking SSH_ASKPASS.
                .env("DISPLAY", "rdbstudio:0");
        }
        #[cfg(not(windows))]
        {
            let script = write_askpass_script(local_port)?;
            cmd.env(ASKPASS_SECRET_ENV, pw)
                .env("SSH_ASKPASS", &script)
                .env("SSH_ASKPASS_REQUIRE", "force")
                // Some OpenSSH builds still check DISPLAY before using askpass.
                .env("DISPLAY", "rdbstudio:0");
            cleanup.0.push(script);
        }
    }

    // Capture stderr to a temp file so we can surface ssh's error on failure.
    let err_path =
        std::env::temp_dir().join(format!("rdb-ssh-{}-{}.log", std::process::id(), local_port));
    let err_file = std::fs::File::create(&err_path)
        .map_err(|e| AppError::msg(format!("ssh stderr temp: {e}")))?;
    cleanup.0.push(err_path.clone());

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(err_file));

    let child = cmd
        .spawn()
        .map_err(|e| AppError::msg(format!("failed to launch ssh: {e}")))?;

    let tunnel = Tunnel {
        child: Mutex::new(Some(child)),
        cleanup: cleanup.take(),
        local_host: local_host.clone(),
        local_port,
    };

    // Wait until the forwarded port accepts connections, or ssh exits early.
    let deadline = Duration::from_secs(15);
    let start = std::time::Instant::now();
    loop {
        // ssh exited before the forward came up → report its stderr.
        if let Some(mut guard) = tunnel.child.try_lock() {
            if let Some(child) = guard.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    drop(guard);
                    let detail = std::fs::read_to_string(&err_path).unwrap_or_default();
                    let detail = detail.trim();
                    return Err(AppError::msg(format!(
                        "SSH tunnel failed ({status}){}{}",
                        if detail.is_empty() { "" } else { ": " },
                        detail
                    )));
                }
            }
        }

        if let Ok(Ok(_stream)) = tokio::time::timeout(
            Duration::from_millis(800),
            tokio::net::TcpStream::connect((local_host.as_str(), local_port)),
        )
        .await
        {
            return Ok(tunnel);
        }

        if start.elapsed() > deadline {
            let detail = std::fs::read_to_string(&err_path).unwrap_or_default();
            let detail = detail.trim();
            return Err(AppError::msg(format!(
                "SSH tunnel timed out after 15s{}{}",
                if detail.is_empty() { "" } else { ": " },
                detail
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Write an executable askpass helper that echoes `$RDB_SSH_PW`. The password
/// itself is passed via the environment, not written into the script file.
#[cfg(not(windows))]
fn write_askpass_script(local_port: u16) -> AppResult<PathBuf> {
    let dir = std::env::temp_dir();
    // pid alone is constant for the whole app, so concurrent tunnels would
    // share one path and one Drop-time `remove_file` target — tearing down one
    // tunnel could delete the script another is still authenticating against.
    // `local_port` is reserved fresh per tunnel, making the name unique.
    let name = format!("rdb-askpass-{}-{}.sh", std::process::id(), local_port);
    let path = dir.join(name);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o700);
    }
    let mut f = opts
        .open(&path)
        .map_err(|e| AppError::msg(format!("askpass temp: {e}")))?;
    f.write_all(
        b"#!/bin/sh\ncase \"$1\" in\n  *\"(yes/no\"*|*\"continue connecting\"*) exit 1 ;;\nesac\nprintf '%s\\n' \"$RDB_SSH_PW\"\n",
    )
    .map_err(|e| AppError::msg(e.to_string()))?;
    drop(f);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| AppError::msg(e.to_string()))?;
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ssh() -> SshConfig {
        SshConfig {
            host: " bastion.example.com ".into(),
            port: 2222,
            username: " ops ".into(),
            auth: Some("password".into()),
            key_path: None,
            password: None,
        }
    }

    #[test]
    fn run_askpass_ignores_normal_launch() {
        let mut out = Vec::new();
        assert_eq!(run_askpass_with(None, Some(OsStr::new("pw")), None, &mut out), None);
        assert_eq!(
            run_askpass_with(Some(OsStr::new("0")), Some(OsStr::new("pw")), None, &mut out),
            None
        );
        assert!(out.is_empty());
    }

    #[test]
    fn run_askpass_writes_verbatim_utf8_with_lf_only() {
        let secret = r#"p@ss%!^&|<>'"$\-n 密码"#;
        let mut out = Vec::new();
        let res = run_askpass_with(
            Some(OsStr::new("1")),
            Some(OsStr::new(secret)),
            Some("ops@bastion's password: "),
            &mut out,
        );
        assert_eq!(res, Some(true));
        assert_eq!(out, format!("{secret}\n").into_bytes());
    }

    #[test]
    fn run_askpass_rejects_host_key_confirmation_and_missing_secret() {
        let mut out = Vec::new();
        assert_eq!(
            run_askpass_with(
                Some(OsStr::new("1")),
                Some(OsStr::new("secret")),
                Some("Are you sure you want to continue connecting (yes/no/[fingerprint])?"),
                &mut out,
            ),
            Some(false)
        );
        assert!(out.is_empty());

        assert_eq!(
            run_askpass_with(Some(OsStr::new("1")), None, Some("Password:"), &mut out),
            Some(false)
        );
        assert!(out.is_empty());
    }

    #[test]
    fn normalize_windows_exe_path_strips_extended_prefix() {
        assert_eq!(
            normalize_windows_exe_path(PathBuf::from(r"\\?\C:\Program Files\rdbstudio\rdbstudio.exe")),
            PathBuf::from(r"C:\Program Files\rdbstudio\rdbstudio.exe")
        );
        assert_eq!(
            normalize_windows_exe_path(PathBuf::from(r"\\?\UNC\server\share\rdbstudio.exe")),
            PathBuf::from(r"\\server\share\rdbstudio.exe")
        );
        assert_eq!(
            normalize_windows_exe_path(PathBuf::from(r"C:\Program Files\rdbstudio\rdbstudio.exe")),
            PathBuf::from(r"C:\Program Files\rdbstudio\rdbstudio.exe")
        );
    }

    #[test]
    fn resolve_self_askpass_exe_requires_hook_registration() {
        let err = resolve_self_askpass_exe(false, Ok(PathBuf::from("rdbstudio.exe"))).unwrap_err();
        assert!(err.to_string().contains("askpass entry point"));
        let ok = resolve_self_askpass_exe(
            true,
            Ok(PathBuf::from(r"\\?\C:\Program Files\rdbstudio\rdbstudio.exe")),
        )
        .unwrap();
        assert_eq!(ok, PathBuf::from(r"C:\Program Files\rdbstudio\rdbstudio.exe"));
    }

    #[test]
    fn build_ssh_args_places_all_options_before_double_dash_and_destination() {
        let ssh = sample_ssh();
        let args: Vec<String> = build_ssh_args(&ssh, "127.0.0.1", 40000, "::1", 6667, true, None)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        let sep = args.iter().position(|a| a == "--").expect("missing -- separator");
        let pref = args
            .iter()
            .position(|a| a == "PreferredAuthentications=password,keyboard-interactive")
            .expect("missing PreferredAuthentications");
        assert!(pref < sep, "options must appear before -- and user@host: {args:?}");
        assert_eq!(args[sep + 1], "ops@bastion.example.com");
        assert_eq!(args.len(), sep + 2);
        assert!(args.contains(&"127.0.0.1:40000:[::1]:6667".to_string()));
    }

    #[test]
    fn build_ssh_args_expands_tilde_for_private_key() {
        let mut ssh = sample_ssh();
        ssh.auth = Some("key".into());
        ssh.key_path = Some("~/.ssh/id_ed25519".into());
        let home = PathBuf::from("/home/tester");
        let args: Vec<String> =
            build_ssh_args(&ssh, "127.0.0.1", 40001, "db.internal", 5432, false, Some(&home))
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();

        let key_idx = args.iter().position(|a| a == "-i").expect("missing -i");
        assert_eq!(args[key_idx + 1], home.join(".ssh/id_ed25519").to_string_lossy());
        assert!(args.contains(&"IdentitiesOnly=yes".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("PreferredAuthentications=")));
    }

    #[test]
    fn expand_tilde_handles_windows_backslash_separator() {
        let home = PathBuf::from("/users/alice");
        assert_eq!(expand_tilde_with(r"~\.ssh\id_rsa", Some(&home)), home.join(r".ssh\id_rsa"));
        assert_eq!(expand_tilde_with("~other/key", Some(&home)), PathBuf::from("~other/key"));
    }

    #[test]
    fn find_ssh_binary_prefers_path_and_falls_back_to_extra_dirs() {
        let dir_path = tempfile::tempdir().unwrap();
        let dir_extra = tempfile::tempdir().unwrap();
        let name = format!("ssh{}", std::env::consts::EXE_SUFFIX);
        let extra_bin = dir_extra.path().join(&name);
        std::fs::write(&extra_bin, b"").unwrap();

        let found_extra = find_ssh_binary_in(
            Some(dir_path.path().as_os_str()),
            &[dir_extra.path().to_path_buf()],
        );
        assert_eq!(found_extra, extra_bin);

        let path_bin = dir_path.path().join(&name);
        std::fs::write(&path_bin, b"").unwrap();
        let found_path = find_ssh_binary_in(
            Some(dir_path.path().as_os_str()),
            &[dir_extra.path().to_path_buf()],
        );
        assert_eq!(found_path, path_bin);
    }

    #[cfg(unix)]
    #[test]
    fn unix_askpass_script_prints_secret_and_rejects_host_key_prompt() {
        use std::os::unix::fs::PermissionsExt;

        let script = write_askpass_script(61234).unwrap();
        let _guard = TempFiles(vec![script.clone()]);

        let mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let secret = r#"-n p@ss%$'"\ 密码"#;
        let out = Command::new(&script)
            .arg("ops@bastion's password: ")
            .env(ASKPASS_SECRET_ENV, secret)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{secret}\n"));

        let rejected = Command::new(&script)
            .arg("Are you sure you want to continue connecting (yes/no/[fingerprint])?")
            .env(ASKPASS_SECRET_ENV, secret)
            .output()
            .unwrap();
        assert!(!rejected.status.success());
        assert!(rejected.stdout.is_empty());
    }
}
