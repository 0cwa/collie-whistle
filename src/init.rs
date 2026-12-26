use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rand::RngCore;

use crate::health;

const DEFAULT_LISTEN: &str = "127.0.0.1:8080";
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
const VERIFY_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOutcome {
    Created,
    Kept,
}

impl FileOutcome {
    fn label(self) -> &'static str {
        match self {
            FileOutcome::Created => "created",
            FileOutcome::Kept => "kept",
        }
    }
}

pub fn print_usage() {
    println!(
        "\
Usage: collie-whistle init [OPTIONS]

Options:
  --config-dir <dir>    Directory for token and env (default: $XDG_CONFIG_HOME/collie-whistle or $HOME/.config/collie-whistle)
  --listen <addr>       Listen SocketAddr for WHISTLE_LISTEN (default: {DEFAULT_LISTEN})
  --systemd-user        Install a hardened systemd user unit
  --enable              Reload and enable --now the systemd user unit (requires --systemd-user)
  --no-verify           Skip health check after --enable (requires --enable)
  -h, --help            Print help"
    );
}

pub fn run(args: &[OsString]) -> i32 {
    let mut config_dir_arg: Option<OsString> = None;
    let mut listen = DEFAULT_LISTEN.to_string();
    let mut systemd_user = false;
    let mut enable = false;
    let mut no_verify = false;

    let mut i = 0;
    while i < args.len() {
        let Some(arg) = args[i].to_str() else {
            eprintln!("collie-whistle init: argument is not valid UTF-8");
            return 2;
        };
        if arg == "-h" || arg == "--help" {
            print_usage();
            return 0;
        } else if arg == "--config-dir" {
            i += 1;
            let Some(val) = args.get(i) else {
                eprintln!("collie-whistle init: --config-dir requires a value");
                return 2;
            };
            config_dir_arg = Some(val.clone());
        } else if let Some(val) = arg.strip_prefix("--config-dir=") {
            config_dir_arg = Some(OsString::from(val));
        } else if arg == "--listen" {
            i += 1;
            let Some(val) = args.get(i).and_then(|s| s.to_str()) else {
                eprintln!("collie-whistle init: --listen requires a valid UTF-8 value");
                return 2;
            };
            listen = val.to_string();
        } else if let Some(val) = arg.strip_prefix("--listen=") {
            listen = val.to_string();
        } else if arg == "--systemd-user" {
            systemd_user = true;
        } else if arg == "--enable" {
            enable = true;
        } else if arg == "--no-verify" {
            no_verify = true;
        } else {
            eprintln!("collie-whistle init: unknown argument {arg:?}");
            return 2;
        }
        i += 1;
    }

    if enable && !systemd_user {
        eprintln!("collie-whistle init: --enable requires --systemd-user");
        return 2;
    }
    if no_verify && !enable {
        eprintln!("collie-whistle init: --no-verify requires --enable");
        return 2;
    }
    if let Err(e) = listen.parse::<SocketAddr>() {
        eprintln!("collie-whistle init: invalid --listen address {listen:?}: {e}");
        return 2;
    }

    let config_dir = match resolve_config_dir(config_dir_arg.as_deref()) {
        Ok(p) => p,
        Err(why) => {
            eprintln!("collie-whistle init: {why}");
            return 2;
        }
    };

    let unit_path = if systemd_user {
        match resolve_systemd_user_unit_path() {
            Ok(p) => Some(p),
            Err(why) => {
                eprintln!("collie-whistle init: {why}");
                return 2;
            }
        }
    } else {
        None
    };

    match execute_init(
        &config_dir,
        &listen,
        unit_path.as_deref(),
        enable,
        no_verify,
    ) {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("collie-whistle init: {why}");
            1
        }
    }
}

fn validate_no_control_bytes(os: &OsStr, label: &str) -> Result<String, String> {
    if os.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if os
            .as_bytes()
            .iter()
            .any(|&b| b == b'\n' || b == b'\r' || b == 0)
        {
            return Err(format!(
                "{label} must not contain newline, carriage return, or NUL bytes"
            ));
        }
    }
    let s = os
        .to_str()
        .ok_or_else(|| format!("{label} must be valid UTF-8"))?;
    if s.bytes().any(|b| b == b'\n' || b == b'\r' || b == 0) {
        return Err(format!(
            "{label} must not contain newline, carriage return, or NUL bytes"
        ));
    }
    Ok(s.to_string())
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::RootDir) | Some(Component::Prefix(_))
                ) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn make_absolute_clean(raw: &OsStr, label: &str) -> Result<PathBuf, String> {
    let validated = validate_no_control_bytes(raw, label)?;
    let path = Path::new(&validated);
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("cannot determine current directory: {e}"))?
            .join(path)
    };
    let clean = normalize_lexical(&abs);
    validate_no_control_bytes(clean.as_os_str(), label)?;
    Ok(clean)
}

fn xdg_or_home_base() -> Result<PathBuf, String> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return make_absolute_clean(&xdg, "XDG_CONFIG_HOME");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            let mut p = make_absolute_clean(&home, "HOME")?;
            p.push(".config");
            return Ok(p);
        }
    }
    Err("cannot determine config directory: set --config-dir, XDG_CONFIG_HOME, or HOME".to_string())
}

pub fn resolve_config_dir(explicit: Option<&OsStr>) -> Result<PathBuf, String> {
    match explicit {
        Some(raw) => make_absolute_clean(raw, "--config-dir"),
        None => {
            let mut base = xdg_or_home_base()?;
            base.push("collie-whistle");
            Ok(base)
        }
    }
}

pub fn resolve_systemd_user_unit_path() -> Result<PathBuf, String> {
    let mut base = xdg_or_home_base()?;
    base.push("systemd");
    base.push("user");
    base.push("collie-whistle.service");
    Ok(base)
}

fn ensure_dir_0700(dir: &Path) -> Result<FileOutcome, String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "refusing config directory {dir:?}: expected a real directory"
                ));
            }
            set_mode_0700(dir)?;
            Ok(FileOutcome::Kept)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Some(parent) = dir.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)
                        .map_err(|err| format!("cannot create {parent:?}: {err}"))?;
                }
            }
            create_dir_0700(dir)?;
            let meta =
                fs::symlink_metadata(dir).map_err(|err| format!("cannot stat {dir:?}: {err}"))?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "refusing config directory {dir:?}: expected a real directory"
                ));
            }
            set_mode_0700(dir)?;
            Ok(FileOutcome::Created)
        }
        Err(e) => Err(format!("cannot inspect {dir:?}: {e}")),
    }
}

#[cfg(unix)]
fn create_dir_0700(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("cannot create directory {dir:?}: {e}"))
}

#[cfg(not(unix))]
fn create_dir_0700(dir: &Path) -> Result<(), String> {
    fs::create_dir(dir).map_err(|e| format!("cannot create directory {dir:?}: {e}"))
}

#[cfg(unix)]
fn set_mode_0700(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("cannot set permissions on {dir:?}: {e}"))
}

#[cfg(not(unix))]
fn set_mode_0700(_dir: &Path) -> Result<(), String> {
    Ok(())
}

fn create_file_if_missing(path: &Path, mode: u32, content: &[u8]) -> Result<FileOutcome, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!(
                    "refusing {path:?}: expected a regular file, not a symlink or special file"
                ));
            }
            Ok(FileOutcome::Kept)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut file = open_create_new(path, mode)?;
            file.write_all(content)
                .map_err(|err| format!("cannot write {path:?}: {err}"))?;
            file.sync_all()
                .map_err(|err| format!("cannot sync {path:?}: {err}"))?;
            Ok(FileOutcome::Created)
        }
        Err(e) => Err(format!("cannot inspect {path:?}: {e}")),
    }
}

#[cfg(unix)]
fn open_create_new(path: &Path, mode: u32) -> Result<fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("cannot create {path:?}: {e}"))
}

#[cfg(not(unix))]
fn open_create_new(path: &Path, _mode: u32) -> Result<fs::File, String> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("cannot create {path:?}: {e}"))
}

fn generate_hex_token_line() -> String {
    use std::fmt::Write;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(65);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out.push('\n');
    out
}

/// Escapes a value for use inside double quotes in a systemd unit directive such as `ExecStart=`.
pub fn escape_systemd_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Escapes `%` specifiers for unquoted systemd path directives such as `EnvironmentFile=`.
/// Systemd does not strip outer double quotes on `EnvironmentFile=`.
pub fn escape_systemd_specifiers(value: &str) -> String {
    value.replace('%', "%%")
}

pub fn render_systemd_user_unit(env_path: &str, exe_path: &str) -> String {
    let env_escaped = escape_systemd_specifiers(env_path);
    let exe_quoted = escape_systemd_quoted(exe_path);
    format!(
        "\
[Unit]
Description=Collie Whistle UnifiedPush server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
EnvironmentFile={env_escaped}
ExecStart={exe_quoted}
Restart=on-failure
RestartSec=5
TimeoutStopSec=5
UMask=0077
NoNewPrivileges=yes
MemoryMax=256M
TasksMax=64

[Install]
WantedBy=default.target
"
    )
}

pub fn read_listen_from_env(env_path: &Path, fallback: &str) -> String {
    let Ok(contents) = fs::read_to_string(env_path) else {
        return fallback.to_string();
    };
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        if let Some(val) = line.strip_prefix("WHISTLE_LISTEN=") {
            let val = val.trim();
            let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
                || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
            {
                &val[1..val.len() - 1]
            } else {
                val
            };
            if !unquoted.is_empty() {
                return unquoted.to_string();
            }
        }
    }
    fallback.to_string()
}

fn execute_init(
    config_dir: &Path,
    listen: &str,
    unit_path: Option<&Path>,
    enable: bool,
    no_verify: bool,
) -> Result<(), String> {
    let dir_outcome = ensure_dir_0700(config_dir)?;

    let token_path = config_dir.join("token");
    let token_path_str = token_path
        .to_str()
        .ok_or_else(|| "token path is not valid UTF-8".to_string())?;
    let token_content = generate_hex_token_line();
    let token_outcome = create_file_if_missing(&token_path, 0o600, token_content.as_bytes())?;

    let env_path = config_dir.join("env");
    let env_path_str = env_path
        .to_str()
        .ok_or_else(|| "env path is not valid UTF-8".to_string())?;
    let env_content = format!("WHISTLE_LISTEN={listen}\nWHISTLE_TOKEN_FILE={token_path_str}\n");
    let env_outcome = create_file_if_missing(&env_path, 0o600, env_content.as_bytes())?;

    let mut unit_outcome: Option<(&Path, FileOutcome)> = None;
    if let Some(unit) = unit_path {
        if let Some(parent) = unit.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create systemd user directory {parent:?}: {e}"))?;
        }
        let exe = std::env::current_exe()
            .map_err(|e| format!("cannot determine current executable path: {e}"))?;
        let exe_str = validate_no_control_bytes(exe.as_os_str(), "executable path")?;
        let unit_content = render_systemd_user_unit(env_path_str, &exe_str);
        let outcome = create_file_if_missing(unit, 0o644, unit_content.as_bytes())?;
        unit_outcome = Some((unit, outcome));
    }

    if enable {
        run_systemctl(&["--user", "daemon-reload"])?;
        run_systemctl(&["--user", "enable", "--now", "collie-whistle.service"])?;
        if !no_verify {
            let effective_listen = read_listen_from_env(&env_path, listen);
            verify_health(&effective_listen)?;
        }
    }

    println!(
        "collie-whistle init complete:\n  config dir: {} ({})\n  token file: {} ({})\n  env file:   {} ({})",
        config_dir.display(),
        dir_outcome.label(),
        token_path.display(),
        token_outcome.label(),
        env_path.display(),
        env_outcome.label()
    );
    if let Some((unit, outcome)) = unit_outcome {
        println!("  user unit:  {} ({})", unit.display(), outcome.label());
    }
    if enable {
        if no_verify {
            println!("  service:    enabled and started (health check skipped)");
        } else {
            println!("  service:    enabled, started, and healthy");
        }
    } else if unit_outcome.is_some() {
        println!("Next: systemctl --user daemon-reload && systemctl --user enable --now collie-whistle.service");
    } else {
        println!("Next: set EnvironmentFile={env_path_str} or run collie-whistle init --systemd-user --enable");
    }

    Ok(())
}

fn run_systemctl(args: &[&str]) -> Result<(), String> {
    let status = Command::new("systemctl")
        .args(args)
        .status()
        .map_err(|e| format!("failed to run systemctl {}: {e}", args.join(" ")))?;
    if !status.success() {
        return Err(format!(
            "systemctl {} failed with status {status}",
            args.join(" ")
        ));
    }
    Ok(())
}

fn verify_health(listen: &str) -> Result<(), String> {
    let url = health::listen_to_health_url(listen)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start async runtime for health verification: {e}"))?;
    let deadline = Instant::now() + VERIFY_TIMEOUT;
    loop {
        let last_err = match rt.block_on(health::probe_once(&url, Duration::from_secs(2))) {
            Ok(()) => return Ok(()),
            Err(why) => why,
        };
        let now = Instant::now();
        if now >= deadline {
            return Err(format!(
                "service started, but health check at {url} failed after {}s: {last_err}",
                VERIFY_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(VERIFY_POLL_INTERVAL.min(deadline - now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_escaping_escapes_special_chars() {
        assert_eq!(
            escape_systemd_quoted(r#"/opt/a "b"\c/%d/collie-whistle"#),
            r#""/opt/a \"b\"\\c/%%d/collie-whistle""#
        );
        assert_eq!(
            escape_systemd_specifiers("/home/u/.config/100%/env"),
            "/home/u/.config/100%%/env"
        );
    }

    #[test]
    fn render_systemd_user_unit_contains_hardening_and_escaped_paths() {
        let unit = render_systemd_user_unit(
            "/home/u/100% config/env",
            r#"/usr/local/bin/collie "whistle" \100%"#,
        );
        assert!(unit.contains("Type=simple\n"));
        assert!(unit.contains("EnvironmentFile=/home/u/100%% config/env\n"));
        assert!(unit.contains(r#"ExecStart="/usr/local/bin/collie \"whistle\" \\100%%""#));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("RestartSec=5\n"));
        assert!(unit.contains("TimeoutStopSec=5\n"));
        assert!(unit.contains("UMask=0077\n"));
        assert!(unit.contains("NoNewPrivileges=yes\n"));
        assert!(unit.contains("MemoryMax=256M\n"));
        assert!(unit.contains("TasksMax=64\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
    }

    #[test]
    fn read_listen_from_env_parses_values_and_falls_back() {
        let dir = std::env::temp_dir().join(format!("whistle-init-env-{}", rand::random::<u64>()));
        fs::create_dir_all(&dir).unwrap();
        let env_path = dir.join("env");
        fs::write(
            &env_path,
            "# comment\nWHISTLE_LISTEN=\"0.0.0.0:9001\"\nWHISTLE_TOKEN_FILE=/x/token\n",
        )
        .unwrap();
        assert_eq!(
            read_listen_from_env(&env_path, "127.0.0.1:8080"),
            "0.0.0.0:9001"
        );

        let missing = dir.join("missing");
        assert_eq!(
            read_listen_from_env(&missing, "127.0.0.1:8080"),
            "127.0.0.1:8080"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reject_control_bytes_in_paths() {
        assert!(validate_no_control_bytes(OsStr::new("/tmp/a\nb"), "dir").is_err());
        assert!(validate_no_control_bytes(OsStr::new("/tmp/a\rb"), "dir").is_err());
        assert!(validate_no_control_bytes(OsStr::new(""), "dir").is_err());
    }
}
