use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rand::RngCore;

use crate::health;
use crate::secrets::{strip_single_trailing_newline, MAX_SECRET_FILE_BYTES};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingKind {
    Token,
    Env,
    Unit,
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

fn validate_systemd_env_path(s: &str, label: &str) -> Result<(), String> {
    if let Some(bad) = s.chars().find(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(c, '\\' | '*' | '?' | '[' | ']' | '"' | '\'')
    }) {
        return Err(format!(
            "{label} contains unsafe character {bad:?} for systemd EnvironmentFile= paths"
        ));
    }
    Ok(())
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
        Some(raw) => {
            let raw_str = validate_no_control_bytes(raw, "--config-dir")?;
            validate_systemd_env_path(&raw_str, "--config-dir")?;
            let clean = make_absolute_clean(raw, "--config-dir")?;
            let clean_str = clean
                .to_str()
                .ok_or_else(|| "--config-dir must be valid UTF-8".to_string())?;
            validate_systemd_env_path(clean_str, "--config-dir")?;
            Ok(clean)
        }
        None => {
            let mut base = xdg_or_home_base()?;
            base.push("collie-whistle");
            let base_str = base
                .to_str()
                .ok_or_else(|| "config directory must be valid UTF-8".to_string())?;
            validate_systemd_env_path(base_str, "config directory")?;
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

#[cfg(unix)]
mod unix_fs {
    use super::*;
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::DirBuilderExt;

    pub struct DirHandle {
        fd: OwnedFd,
    }

    impl DirHandle {
        pub fn as_raw_fd(&self) -> RawFd {
            self.fd.as_raw_fd()
        }
    }

    struct UnlinkGuard<'a> {
        dir_fd: RawFd,
        name: &'a CString,
    }

    impl Drop for UnlinkGuard<'_> {
        fn drop(&mut self) {
            // SAFETY: `dir_fd` is an open directory descriptor and `name` is a valid C string.
            unsafe {
                libc::unlinkat(self.dir_fd, self.name.as_ptr(), 0);
            }
        }
    }

    fn to_cstring(path: &OsStr, label: &str) -> Result<CString, String> {
        CString::new(path.as_bytes()).map_err(|_| format!("{label} contains interior NUL byte"))
    }

    fn open_dir_nofollow(c_dir: &CString) -> std::io::Result<OwnedFd> {
        // SAFETY: `c_dir` is a valid NUL-terminated path string.
        let fd = unsafe {
            libc::open(
                c_dir.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            // SAFETY: `fd` was just returned by a successful `open` call.
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    }

    fn fstat_fd(fd: RawFd, label: &Path) -> Result<libc::stat, String> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `st` is valid for writing a `libc::stat`.
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(format!(
                "cannot stat {label:?}: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(st)
    }

    pub fn open_or_create_dir(
        dir: &Path,
        create_mode: u32,
        require_private: bool,
    ) -> Result<(DirHandle, FileOutcome), String> {
        let c_dir = to_cstring(dir.as_os_str(), "directory path")?;
        let (fd, outcome) = match open_dir_nofollow(&c_dir) {
            Ok(fd) => (fd, FileOutcome::Kept),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                if let Some(parent) = dir.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent)
                            .map_err(|err| format!("cannot create {parent:?}: {err}"))?;
                    }
                }
                let created = match fs::DirBuilder::new().mode(create_mode).create(dir) {
                    Ok(()) => FileOutcome::Created,
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => FileOutcome::Kept,
                    Err(err) => return Err(format!("cannot create directory {dir:?}: {err}")),
                };
                let fd = open_dir_nofollow(&c_dir).map_err(|err| match err.raw_os_error() {
                    Some(libc::ELOOP) | Some(libc::ENOTDIR) => format!(
                        "refusing directory {dir:?}: expected a real directory, not a symlink or file"
                    ),
                    _ => format!("cannot open directory {dir:?}: {err}"),
                })?;
                (fd, created)
            }
            Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) => {
                return Err(format!(
                    "refusing directory {dir:?}: expected a real directory, not a symlink or file"
                ));
            }
            Err(e) => return Err(format!("cannot open directory {dir:?}: {e}")),
        };

        let st = fstat_fd(fd.as_raw_fd(), dir)?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(format!("refusing {dir:?}: expected a directory"));
        }
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        let euid = unsafe { libc::geteuid() };
        if st.st_uid != euid {
            return Err(format!(
                "refusing directory {dir:?}: owned by uid {}, expected {euid}",
                st.st_uid
            ));
        }
        if require_private && (st.st_mode & 0o077) != 0 {
            return Err(format!(
                "refusing config directory {dir:?}: permissions {:04o} are group/world-accessible (expected 0700)",
                st.st_mode & 0o777
            ));
        }

        Ok((DirHandle { fd }, outcome))
    }

    fn fsync_dir(dir_fd: RawFd, dir_path: &Path) -> Result<(), String> {
        // SAFETY: `dir_fd` is an open directory descriptor.
        if unsafe { libc::fsync(dir_fd) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINVAL) {
                return Err(format!("cannot sync directory {dir_path:?}: {err}"));
            }
        }
        Ok(())
    }

    pub fn open_readonly_in_dir(
        dir: &DirHandle,
        dir_path: &Path,
        name: &str,
    ) -> Result<fs::File, String> {
        let c_name = to_cstring(OsStr::new(name), "file name")?;
        let full = dir_path.join(name);
        // SAFETY: `dir.as_raw_fd()` is an open directory descriptor and `c_name` is a valid C string.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(format!(
                "cannot open {full:?}: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `fd` was just returned by `openat`.
        let file = fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let meta = file
            .metadata()
            .map_err(|e| format!("cannot stat {full:?}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("refusing {full:?}: not a regular file"));
        }
        Ok(file)
    }

    fn verify_existing_file(
        dir: &DirHandle,
        dir_path: &Path,
        name: &str,
        c_name: &CString,
        kind: ExistingKind,
    ) -> Result<(), String> {
        let full = dir_path.join(name);
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir.as_raw_fd()` is open, `c_name` is valid, `st` is writable.
        if unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                c_name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(format!(
                "cannot inspect existing {full:?}: {}",
                std::io::Error::last_os_error()
            ));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(format!(
                "refusing {full:?}: expected a regular file, not a symlink or special file"
            ));
        }
        if st.st_size <= 0 {
            return Err(format!("refusing existing empty file {full:?}"));
        }
        if kind == ExistingKind::Token {
            let file = open_readonly_in_dir(dir, dir_path, name)?;
            let mut buf = Vec::new();
            file.take((MAX_SECRET_FILE_BYTES + 1) as u64)
                .read_to_end(&mut buf)
                .map_err(|e| format!("cannot read existing token file {full:?}: {e}"))?;
            if buf.len() > MAX_SECRET_FILE_BYTES {
                return Err(format!(
                    "refusing existing token file {full:?}: exceeds {MAX_SECRET_FILE_BYTES} bytes"
                ));
            }
            let raw = String::from_utf8(buf)
                .map_err(|_| format!("refusing existing token file {full:?}: not valid UTF-8"))?;
            strip_single_trailing_newline(&raw)
                .parse::<collie_whistle::Token>()
                .map_err(|why| format!("refusing existing token file {full:?}: {why}"))?;
        }
        Ok(())
    }

    pub fn create_file_if_missing_in_dir(
        dir: &DirHandle,
        dir_path: &Path,
        final_name: &str,
        mode: libc::mode_t,
        content: &[u8],
        kind: ExistingKind,
    ) -> Result<FileOutcome, String> {
        let final_cstr = to_cstring(OsStr::new(final_name), "file name")?;
        let tmp_name = format!(
            ".{final_name}.tmp.{}.{:016x}",
            std::process::id(),
            rand::random::<u64>()
        );
        let tmp_cstr = to_cstring(OsStr::new(&tmp_name), "temporary file name")?;
        let full_final = dir_path.join(final_name);

        // SAFETY: `dir.as_raw_fd()` is an open directory descriptor and `tmp_cstr` is valid.
        let tmp_fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                tmp_cstr.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode,
            )
        };
        if tmp_fd < 0 {
            return Err(format!(
                "cannot create temporary file for {full_final:?}: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `tmp_fd` was just returned by `openat`.
        let mut tmp_file = fs::File::from(unsafe { OwnedFd::from_raw_fd(tmp_fd) });
        let _unlink_guard = UnlinkGuard {
            dir_fd: dir.as_raw_fd(),
            name: &tmp_cstr,
        };

        tmp_file
            .write_all(content)
            .map_err(|e| format!("cannot write {full_final:?}: {e}"))?;
        tmp_file
            .sync_all()
            .map_err(|e| format!("cannot sync {full_final:?}: {e}"))?;
        drop(tmp_file);

        // SAFETY: both descriptors refer to `dir.as_raw_fd()`, both names are valid C strings.
        let rc = unsafe {
            libc::linkat(
                dir.as_raw_fd(),
                tmp_cstr.as_ptr(),
                dir.as_raw_fd(),
                final_cstr.as_ptr(),
                0,
            )
        };
        if rc == 0 {
            drop(_unlink_guard);
            fsync_dir(dir.as_raw_fd(), dir_path)?;
            Ok(FileOutcome::Created)
        } else {
            let err = std::io::Error::last_os_error();
            drop(_unlink_guard);
            if err.raw_os_error() == Some(libc::EEXIST) {
                verify_existing_file(dir, dir_path, final_name, &final_cstr, kind)?;
                Ok(FileOutcome::Kept)
            } else {
                Err(format!("cannot publish {full_final:?}: {err}"))
            }
        }
    }
}

#[cfg(not(unix))]
fn create_file_if_missing_non_unix(
    path: &Path,
    content: &[u8],
    kind: ExistingKind,
) -> Result<FileOutcome, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!(
                    "refusing {path:?}: expected a regular file, not a symlink or special file"
                ));
            }
            if meta.len() == 0 {
                return Err(format!("refusing existing empty file {path:?}"));
            }
            if kind == ExistingKind::Token {
                let raw = fs::read_to_string(path)
                    .map_err(|e| format!("cannot read existing token file {path:?}: {e}"))?;
                strip_single_trailing_newline(&raw)
                    .parse::<collie_whistle::Token>()
                    .map_err(|why| format!("refusing existing token file {path:?}: {why}"))?;
            }
            Ok(FileOutcome::Kept)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|err| format!("cannot create {path:?}: {err}"))?;
            file.write_all(content)
                .map_err(|err| format!("cannot write {path:?}: {err}"))?;
            file.sync_all()
                .map_err(|err| format!("cannot sync {path:?}: {err}"))?;
            Ok(FileOutcome::Created)
        }
        Err(e) => Err(format!("cannot inspect {path:?}: {e}")),
    }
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

pub fn render_systemd_user_unit(env_path: &str, token_path: &str, exe_path: &str) -> String {
    let token_env_quoted = escape_systemd_quoted(&format!("WHISTLE_TOKEN_FILE={token_path}"));
    let env_escaped = escape_systemd_specifiers(env_path);
    let exe_quoted = escape_systemd_quoted(exe_path);
    format!(
        "\
[Unit]
Description=Collie Whistle UnifiedPush server
After=network-online.target
Wants=network-online.target

[Service]
Type=notify
Environment={token_env_quoted}
EnvironmentFile={env_escaped}
ExecStart={exe_quoted}
Restart=on-failure
RestartSec=5
TimeoutStopSec=5
UMask=0077
NoNewPrivileges=yes
MemoryMax=256M

[Install]
WantedBy=default.target
"
    )
}

pub fn extract_unit_env_file(unit_contents: &str) -> Option<String> {
    for raw_line in unit_contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(val) = line.strip_prefix("EnvironmentFile=") {
            let val = val.trim();
            let val = val.strip_prefix('-').unwrap_or(val).trim();
            if !val.is_empty() {
                return Some(val.replace("%%", "%"));
            }
        }
    }
    None
}

fn verify_unit_env_file_matches(
    unit_contents: &str,
    unit_path: &Path,
    expected_env: &Path,
) -> Result<(), String> {
    let Some(unit_env_raw) = extract_unit_env_file(unit_contents) else {
        return Err(format!(
            "existing systemd user unit {unit_path:?} has no EnvironmentFile= line (expected {})",
            expected_env.display()
        ));
    };
    let expected_canon = fs::canonicalize(expected_env)
        .map_err(|e| format!("cannot canonicalize {expected_env:?}: {e}"))?;
    let unit_env_canon = fs::canonicalize(Path::new(&unit_env_raw)).map_err(|e| {
        format!(
            "existing systemd user unit {unit_path:?} sets EnvironmentFile={unit_env_raw:?}, which cannot be resolved ({e}) and does not match {}",
            expected_canon.display()
        )
    })?;
    if unit_env_canon != expected_canon {
        return Err(format!(
            "existing systemd user unit {unit_path:?} uses EnvironmentFile={unit_env_raw:?} ({}), which does not match requested env file {} ({})",
            unit_env_canon.display(),
            expected_env.display(),
            expected_canon.display()
        ));
    }
    Ok(())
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
    let config_dir_str = validate_no_control_bytes(config_dir.as_os_str(), "--config-dir")?;
    validate_systemd_env_path(&config_dir_str, "--config-dir")?;

    let token_path = config_dir.join("token");
    let token_path_str = token_path
        .to_str()
        .ok_or_else(|| "token path is not valid UTF-8".to_string())?;
    let env_path = config_dir.join("env");
    let env_path_str = env_path
        .to_str()
        .ok_or_else(|| "env path is not valid UTF-8".to_string())?;

    let token_content = generate_hex_token_line();
    let env_content = format!("WHISTLE_LISTEN={listen}\n");

    #[cfg(unix)]
    let (dir_outcome, token_outcome, env_outcome, unit_outcome, existing_unit_contents) = {
        let (cfg_dir_fd, dir_outcome) = unix_fs::open_or_create_dir(config_dir, 0o700, true)?;
        let token_outcome = unix_fs::create_file_if_missing_in_dir(
            &cfg_dir_fd,
            config_dir,
            "token",
            0o600,
            token_content.as_bytes(),
            ExistingKind::Token,
        )?;
        let env_outcome = unix_fs::create_file_if_missing_in_dir(
            &cfg_dir_fd,
            config_dir,
            "env",
            0o600,
            env_content.as_bytes(),
            ExistingKind::Env,
        )?;

        let mut unit_outcome: Option<(&Path, FileOutcome)> = None;
        let mut existing_unit_contents: Option<String> = None;
        if let Some(unit) = unit_path {
            let unit_dir = unit
                .parent()
                .ok_or_else(|| format!("invalid systemd user unit path {unit:?}"))?;
            let unit_name = unit
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| format!("invalid systemd user unit file name {unit:?}"))?;
            let (unit_dir_fd, _) = unix_fs::open_or_create_dir(unit_dir, 0o755, false)?;
            let exe = std::env::current_exe()
                .map_err(|e| format!("cannot determine current executable path: {e}"))?;
            let exe_str = validate_no_control_bytes(exe.as_os_str(), "executable path")?;
            let unit_content = render_systemd_user_unit(env_path_str, token_path_str, &exe_str);
            let outcome = unix_fs::create_file_if_missing_in_dir(
                &unit_dir_fd,
                unit_dir,
                unit_name,
                0o644,
                unit_content.as_bytes(),
                ExistingKind::Unit,
            )?;
            if outcome == FileOutcome::Kept && enable {
                let mut f = unix_fs::open_readonly_in_dir(&unit_dir_fd, unit_dir, unit_name)?;
                let mut s = String::new();
                f.read_to_string(&mut s)
                    .map_err(|e| format!("cannot read existing unit {unit:?}: {e}"))?;
                existing_unit_contents = Some(s);
            }
            unit_outcome = Some((unit, outcome));
        }
        (
            dir_outcome,
            token_outcome,
            env_outcome,
            unit_outcome,
            existing_unit_contents,
        )
    };

    #[cfg(not(unix))]
    let (dir_outcome, token_outcome, env_outcome, unit_outcome, existing_unit_contents) = {
        let dir_outcome = match fs::symlink_metadata(config_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(format!(
                        "refusing config directory {config_dir:?}: expected a real directory"
                    ));
                }
                FileOutcome::Kept
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(config_dir)
                    .map_err(|err| format!("cannot create directory {config_dir:?}: {err}"))?;
                FileOutcome::Created
            }
            Err(e) => return Err(format!("cannot inspect {config_dir:?}: {e}")),
        };
        let token_outcome = create_file_if_missing_non_unix(
            &token_path,
            token_content.as_bytes(),
            ExistingKind::Token,
        )?;
        let env_outcome =
            create_file_if_missing_non_unix(&env_path, env_content.as_bytes(), ExistingKind::Env)?;
        let mut unit_outcome: Option<(&Path, FileOutcome)> = None;
        let mut existing_unit_contents: Option<String> = None;
        if let Some(unit) = unit_path {
            if let Some(parent) = unit.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create systemd user directory {parent:?}: {e}"))?;
            }
            let exe = std::env::current_exe()
                .map_err(|e| format!("cannot determine current executable path: {e}"))?;
            let exe_str = validate_no_control_bytes(exe.as_os_str(), "executable path")?;
            let unit_content = render_systemd_user_unit(env_path_str, token_path_str, &exe_str);
            let outcome =
                create_file_if_missing_non_unix(unit, unit_content.as_bytes(), ExistingKind::Unit)?;
            if outcome == FileOutcome::Kept && enable {
                let s = fs::read_to_string(unit)
                    .map_err(|e| format!("cannot read existing unit {unit:?}: {e}"))?;
                existing_unit_contents = Some(s);
            }
            unit_outcome = Some((unit, outcome));
        }
        (
            dir_outcome,
            token_outcome,
            env_outcome,
            unit_outcome,
            existing_unit_contents,
        )
    };

    if enable {
        if let (Some((unit, FileOutcome::Kept)), Some(unit_contents)) =
            (unit_outcome, existing_unit_contents.as_deref())
        {
            verify_unit_env_file_matches(unit_contents, unit, &env_path)?;
        }
        run_systemctl(&["--user", "daemon-reload"])?;
        run_systemctl(&["--user", "enable", "--now", "collie-whistle.service"])?;
        run_systemctl(&["--user", "is-active", "--quiet", "collie-whistle.service"])?;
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
        println!(
            "Next: set WHISTLE_TOKEN_FILE={token_path_str} and EnvironmentFile={env_path_str}, or run collie-whistle init --systemd-user --enable"
        );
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
    let res = loop {
        let last_err = match rt.block_on(health::probe_once(&url, Duration::from_secs(2))) {
            Ok(()) => break Ok(()),
            Err(why) => why,
        };
        let now = Instant::now();
        if now >= deadline {
            break Err(format!(
                "service started, but health check at {url} failed after {}s: {last_err}",
                VERIFY_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(VERIFY_POLL_INTERVAL.min(deadline - now));
    };
    rt.shutdown_background();
    res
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
            "/home/u/100%/env",
            "/home/u/100%/token",
            r#"/usr/local/bin/collie "whistle" \100%"#,
        );
        assert!(unit.contains("Type=notify\n"));
        assert!(unit.contains("Environment=\"WHISTLE_TOKEN_FILE=/home/u/100%%/token\"\n"));
        assert!(unit.contains("EnvironmentFile=/home/u/100%%/env\n"));
        assert!(unit.contains(r#"ExecStart="/usr/local/bin/collie \"whistle\" \\100%%""#));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("RestartSec=5\n"));
        assert!(unit.contains("TimeoutStopSec=5\n"));
        assert!(unit.contains("UMask=0077\n"));
        assert!(unit.contains("NoNewPrivileges=yes\n"));
        assert!(unit.contains("MemoryMax=256M\n"));
        assert!(!unit.contains("TasksMax="));
        assert!(unit.contains("WantedBy=default.target\n"));
    }

    #[test]
    fn read_listen_from_env_parses_values_and_falls_back() {
        let dir = std::env::temp_dir().join(format!("whistle-init-env-{}", rand::random::<u64>()));
        fs::create_dir_all(&dir).unwrap();
        let env_path = dir.join("env");
        fs::write(&env_path, "# comment\nWHISTLE_LISTEN=\"0.0.0.0:9001\"\n").unwrap();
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
    fn reject_control_bytes_and_unsafe_systemd_chars_in_paths() {
        assert!(validate_no_control_bytes(OsStr::new("/tmp/a\nb"), "dir").is_err());
        assert!(validate_no_control_bytes(OsStr::new("/tmp/a\rb"), "dir").is_err());
        assert!(validate_no_control_bytes(OsStr::new(""), "dir").is_err());

        for bad in [
            "/tmp/a b",
            "/tmp/a\tb",
            "/tmp/a\\b",
            "/tmp/a*b",
            "/tmp/a?b",
            "/tmp/a[b]",
            "/tmp/a\"b",
            "/tmp/a'b",
        ] {
            assert!(
                validate_systemd_env_path(bad, "--config-dir").is_err(),
                "expected error for {bad:?}"
            );
        }
        assert!(validate_systemd_env_path("/tmp/100%/collie-whistle", "--config-dir").is_ok());
    }

    #[test]
    fn verify_unit_env_file_matches_detects_match_and_mismatch() {
        let dir = std::env::temp_dir().join(format!("whistle-unit-env-{}", rand::random::<u64>()));
        let dir_a = dir.join("100%a");
        let dir_b = dir.join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        let env_a = dir_a.join("env");
        let env_b = dir_b.join("env");
        fs::write(&env_a, "WHISTLE_LISTEN=127.0.0.1:8080\n").unwrap();
        fs::write(&env_b, "WHISTLE_LISTEN=127.0.0.1:8081\n").unwrap();

        let unit_path = dir.join("collie-whistle.service");
        let unit_a = render_systemd_user_unit(
            env_a.to_str().unwrap(),
            dir_a.join("token").to_str().unwrap(),
            "/usr/bin/collie-whistle",
        );
        assert!(verify_unit_env_file_matches(&unit_a, &unit_path, &env_a).is_ok());
        assert!(verify_unit_env_file_matches(&unit_a, &unit_path, &env_b).is_err());
        assert!(
            verify_unit_env_file_matches("[Service]\nType=notify\n", &unit_path, &env_a).is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
