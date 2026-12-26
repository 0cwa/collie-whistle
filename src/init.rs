use std::ffi::{OsStr, OsString};
use std::fs;
#[cfg(unix)]
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use rand::RngCore;

#[cfg(unix)]
use crate::health;
#[cfg(unix)]
use crate::secrets::{strip_single_trailing_newline, MAX_SECRET_FILE_BYTES};

#[cfg(unix)]
const DEFAULT_LISTEN: &str = "127.0.0.1:8080";
#[cfg(unix)]
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(unix)]
const VERIFY_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOutcome {
    Created,
    Kept,
}

#[cfg(unix)]
impl FileOutcome {
    fn label(self) -> &'static str {
        match self {
            FileOutcome::Created => "created",
            FileOutcome::Kept => "kept",
        }
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingKind {
    Token,
    Env,
    Unit,
}

#[cfg(unix)]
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

#[cfg(not(unix))]
pub fn run(_args: &[OsString]) -> i32 {
    eprintln!("collie-whistle init: init is only supported on Unix platforms");
    1
}

#[cfg(unix)]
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

    let config_dir = match resolve_config_dir(config_dir_arg.as_deref(), systemd_user) {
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

#[cfg(any(unix, test))]
fn validate_no_control_bytes(os: &OsStr, label: &str) -> Result<String, String> {
    if os.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if os.as_bytes().iter().any(|&b| b.is_ascii_control()) {
            return Err(format!(
                "{label} must not contain NUL or control characters"
            ));
        }
    }
    let s = os
        .to_str()
        .ok_or_else(|| format!("{label} must be valid UTF-8"))?;
    if s.chars().any(char::is_control) {
        return Err(format!(
            "{label} must not contain NUL or control characters"
        ));
    }
    Ok(s.to_string())
}

#[cfg(any(unix, test))]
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

#[cfg(any(unix, test))]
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

#[cfg(any(unix, test))]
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

#[cfg(any(unix, test))]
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

#[cfg(any(unix, test))]
pub fn resolve_config_dir(explicit: Option<&OsStr>, systemd_user: bool) -> Result<PathBuf, String> {
    match explicit {
        Some(raw) => {
            let raw_str = validate_no_control_bytes(raw, "--config-dir")?;
            if systemd_user {
                validate_systemd_env_path(&raw_str, "--config-dir")?;
            }
            let clean = make_absolute_clean(raw, "--config-dir")?;
            let clean_str = clean
                .to_str()
                .ok_or_else(|| "--config-dir must be valid UTF-8".to_string())?;
            if systemd_user {
                validate_systemd_env_path(clean_str, "--config-dir")?;
            }
            Ok(clean)
        }
        None => {
            let mut base = xdg_or_home_base()?;
            base.push("collie-whistle");
            let base_str = base
                .to_str()
                .ok_or_else(|| "config directory must be valid UTF-8".to_string())?;
            if systemd_user {
                validate_systemd_env_path(base_str, "config directory")?;
            }
            Ok(base)
        }
    }
}

#[cfg(any(unix, test))]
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

    fn verify_existing_stat(
        dir: &DirHandle,
        dir_path: &Path,
        name: &str,
        st: &libc::stat,
        kind: ExistingKind,
    ) -> Result<(), String> {
        let full = dir_path.join(name);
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
        verify_existing_stat(dir, dir_path, name, &st, kind)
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
        let full_final = dir_path.join(final_name);

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir.as_raw_fd()` is open, `final_cstr` is valid, `st` is writable.
        if unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                final_cstr.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
        {
            verify_existing_stat(dir, dir_path, final_name, &st, kind)?;
            return Ok(FileOutcome::Kept);
        }
        let stat_err = std::io::Error::last_os_error();
        if stat_err.raw_os_error() != Some(libc::ENOENT) {
            return Err(format!("cannot inspect {full_final:?}: {stat_err}"));
        }

        let tmp_name = format!(
            ".{final_name}.tmp.{}.{:016x}",
            std::process::id(),
            rand::random::<u64>()
        );
        let tmp_cstr = to_cstring(OsStr::new(&tmp_name), "temporary file name")?;

        // SAFETY: `dir.as_raw_fd()` is an open directory descriptor and `tmp_cstr` is valid.
        let tmp_fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                tmp_cstr.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode as libc::c_uint,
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

#[cfg(unix)]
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
#[cfg(any(unix, test))]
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
#[cfg(any(unix, test))]
pub fn escape_systemd_specifiers(value: &str) -> String {
    value.replace('%', "%%")
}

#[cfg(any(unix, test))]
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

#[cfg(any(unix, test))]
#[derive(Debug, PartialEq, Eq)]
struct ParsedServiceUnit {
    service_type: String,
    env_files: Vec<String>,
}

#[cfg(any(unix, test))]
fn parse_service_unit(unit_contents: &str) -> ParsedServiceUnit {
    let mut service_type = "simple".to_string();
    let mut env_files = Vec::new();
    let mut in_service = false;

    let mut lines = unit_contents
        .lines()
        .filter(|line| !line.trim_start().starts_with(['#', ';']));
    while let Some(raw_line) = lines.next() {
        let mut logical = raw_line.to_string();
        // An unescaped trailing backslash joins the next non-comment line with a space.
        while (logical.len() - logical.trim_end_matches('\\').len()) % 2 == 1 {
            logical.pop();
            logical.push(' ');
            let Some(next) = lines.next() else {
                break;
            };
            logical.push_str(next);
        }
        let line = logical.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_service = line == "[Service]";
            continue;
        }
        if !in_service {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        if key == "Type" {
            service_type = if val.is_empty() {
                "simple".to_string()
            } else {
                val.to_string()
            };
        } else if key == "EnvironmentFile" {
            if val.is_empty() {
                env_files.clear();
            } else {
                let path = val.strip_prefix('-').unwrap_or(val).trim();
                env_files.push(path.replace("%%", "%"));
            }
        }
    }

    ParsedServiceUnit {
        service_type,
        env_files,
    }
}

#[cfg(any(unix, test))]
fn verify_unit_matches(
    unit_contents: &str,
    unit_path: &Path,
    expected_env: &Path,
) -> Result<(), String> {
    let parsed = parse_service_unit(unit_contents);
    if parsed.service_type != "notify" {
        return Err(format!(
            "existing systemd user unit {unit_path:?} has Type={:?} (expected \"notify\")",
            parsed.service_type
        ));
    }
    if parsed.env_files.is_empty() {
        return Err(format!(
            "existing systemd user unit {unit_path:?} has no effective EnvironmentFile= line (expected {})",
            expected_env.display()
        ));
    }
    if parsed.env_files.len() != 1 {
        return Err(format!(
            "existing systemd user unit {unit_path:?} has multiple effective EnvironmentFile= entries ({:?}); expected a single entry matching {}",
            parsed.env_files,
            expected_env.display()
        ));
    }
    let unit_env_raw = &parsed.env_files[0];
    let expected_canon = fs::canonicalize(expected_env)
        .map_err(|e| format!("cannot canonicalize {expected_env:?}: {e}"))?;
    let unit_env_canon = fs::canonicalize(Path::new(unit_env_raw)).map_err(|e| {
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

#[cfg(any(unix, test))]
fn parse_systemctl_environment_files(val: &str) -> Vec<String> {
    let mut s = val.trim();
    if s.is_empty() {
        return Vec::new();
    }
    const METADATA: &str = " (ignore_errors=";
    if !s.contains(METADATA) {
        return s.split_whitespace().map(|p| p.to_string()).collect();
    }
    let mut out = Vec::new();
    while !s.is_empty() {
        if let Some(idx) = s.find(METADATA) {
            let path_part = s[..idx].trim();
            let after = &s[idx..];
            if let Some(end_paren) = after.find(')') {
                if !path_part.is_empty() {
                    out.push(path_part.to_string());
                }
                s = after[end_paren + 1..].trim_start();
                continue;
            }
        }
        out.extend(s.split_whitespace().map(|p| p.to_string()));
        break;
    }
    out
}

#[cfg(any(unix, test))]
fn verify_systemctl_show_output(stdout: &str, expected_env: &Path) -> Result<(), String> {
    let mut service_type: Option<&str> = None;
    let mut env_files = Vec::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if let Some(v) = line.strip_prefix("Type=") {
            service_type = Some(v.trim());
        } else if let Some(v) = line.strip_prefix("EnvironmentFiles=") {
            env_files.extend(parse_systemctl_environment_files(v));
        }
    }

    let Some(ty) = service_type else {
        return Err("systemctl show did not report Type= for collie-whistle.service".to_string());
    };
    if ty != "notify" {
        return Err(format!(
            "loaded systemd user unit collie-whistle.service has effective Type={ty:?} (expected \"notify\")"
        ));
    }

    if env_files.is_empty() {
        return Err(format!(
            "loaded systemd user unit collie-whistle.service has no effective EnvironmentFiles= (expected {})",
            expected_env.display()
        ));
    }

    let [entry] = env_files.as_slice() else {
        return Err(format!(
            "loaded systemd user unit collie-whistle.service has multiple EnvironmentFiles entries ({env_files:?}), expected only {}",
            expected_env.display()
        ));
    };
    let expected_canon = fs::canonicalize(expected_env)
        .map_err(|e| format!("cannot canonicalize {expected_env:?}: {e}"))?;
    let entry_canon = fs::canonicalize(entry).map_err(|e| {
        format!(
            "loaded systemd user unit collie-whistle.service uses EnvironmentFiles entry {entry:?}, which cannot be resolved ({e}) and does not match {}",
            expected_canon.display()
        )
    })?;
    if entry_canon != expected_canon {
        return Err(format!(
            "loaded systemd user unit collie-whistle.service uses conflicting EnvironmentFiles entry {entry:?} ({}), expected {}",
            entry_canon.display(),
            expected_canon.display()
        ));
    }

    Ok(())
}

#[cfg(any(unix, test))]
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

#[cfg(unix)]
fn execute_init(
    config_dir: &Path,
    listen: &str,
    unit_path: Option<&Path>,
    enable: bool,
    no_verify: bool,
) -> Result<(), String> {
    let config_dir_str = validate_no_control_bytes(config_dir.as_os_str(), "--config-dir")?;
    if unit_path.is_some() {
        validate_systemd_env_path(&config_dir_str, "--config-dir")?;
    }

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

    if enable {
        if let (Some((unit, FileOutcome::Kept)), Some(unit_contents)) =
            (unit_outcome, existing_unit_contents.as_deref())
        {
            verify_unit_matches(unit_contents, unit, &env_path)?;
        }
        run_systemctl(&["--user", "daemon-reload"])?;
        verify_systemctl_show(&env_path)?;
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

#[cfg(unix)]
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

#[cfg(unix)]
fn verify_systemctl_show(expected_env: &Path) -> Result<(), String> {
    let args = [
        "--user",
        "show",
        "--property=Type",
        "--property=EnvironmentFiles",
        "collie-whistle.service",
    ];
    let output = Command::new("systemctl")
        .args(args)
        .output()
        .map_err(|e| format!("failed to run systemctl {}: {e}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!(
                "systemctl {} failed with status {}",
                args.join(" "),
                output.status
            )
        } else {
            format!(
                "systemctl {} failed with status {}: {detail}",
                args.join(" "),
                output.status
            )
        });
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| "systemctl show output is not valid UTF-8".to_string())?;
    verify_systemctl_show_output(&stdout, expected_env)
}

#[cfg(unix)]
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
        assert!(resolve_config_dir(Some(OsStr::new("/tmp/cfg dir")), false).is_ok());
        assert!(resolve_config_dir(Some(OsStr::new("/tmp/cfg dir")), true).is_err());
    }

    #[test]
    fn verify_unit_matches_parses_service_type_and_env_files() {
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
        assert!(verify_unit_matches(&unit_a, &unit_path, &env_a).is_ok());
        assert!(verify_unit_matches(&unit_a, &unit_path, &env_b).is_err());

        let continued = format!(
            "[Service]\nType=\\\n# comment\n  notify\nEnvironmentFile=\\\n  {}\n",
            env_a.display()
        );
        assert!(verify_unit_matches(&continued, &unit_path, &env_a).is_ok());

        // Missing EnvironmentFile=
        assert!(verify_unit_matches("[Service]\nType=notify\n", &unit_path, &env_a).is_err());

        // Omitted Type= defaults to simple and must be rejected.
        let omitted_type = format!(
            "[Service]\nEnvironmentFile={}\n",
            escape_systemd_specifiers(env_a.to_str().unwrap())
        );
        assert!(verify_unit_matches(&omitted_type, &unit_path, &env_a).is_err());

        // Last Type= wins; Type=simple after Type=notify is rejected.
        let overridden_simple = format!(
            "[Service]\nType=notify\nType=simple\nEnvironmentFile={}\n",
            escape_systemd_specifiers(env_a.to_str().unwrap())
        );
        assert!(verify_unit_matches(&overridden_simple, &unit_path, &env_a).is_err());

        // Empty EnvironmentFile= resets earlier entries; leading '-' stripped before '%%' -> '%'.
        let reset_and_dash = format!(
            "[Unit]\nType=simple\nEnvironmentFile={}\n[Service]\nType=simple\nType=notify\nEnvironmentFile={}\nEnvironmentFile=\nEnvironmentFile=-{}\n",
            env_b.display(),
            env_b.display(),
            escape_systemd_specifiers(env_a.to_str().unwrap())
        );
        assert!(verify_unit_matches(&reset_and_dash, &unit_path, &env_a).is_ok());

        // Multiple effective EnvironmentFile= entries rejected.
        let multiple = format!(
            "[Service]\nType=notify\nEnvironmentFile={}\nEnvironmentFile={}\n",
            escape_systemd_specifiers(env_a.to_str().unwrap()),
            env_b.display()
        );
        assert!(verify_unit_matches(&multiple, &unit_path, &env_a).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_systemctl_show_output_checks_type_and_env_files() {
        let dir = std::env::temp_dir().join(format!("whistle-show-{}", rand::random::<u64>()));
        fs::create_dir_all(&dir).unwrap();
        let env_a = dir.join("cfg(ignore_errors=no)");
        let env_b = dir.join("env_b");
        fs::write(&env_a, "WHISTLE_LISTEN=127.0.0.1:8080\n").unwrap();
        fs::write(&env_b, "WHISTLE_LISTEN=127.0.0.1:8081\n").unwrap();

        let ok_out = format!(
            "Type=notify\nEnvironmentFiles={} (ignore_errors=no)\n",
            env_a.display()
        );
        assert!(verify_systemctl_show_output(&ok_out, &env_a).is_ok());

        // Stub format without (ignore_errors=...) also works.
        let stub_out = format!("Type=notify\nEnvironmentFiles={}\n", env_a.display());
        assert!(verify_systemctl_show_output(&stub_out, &env_a).is_ok());

        // Conflicting second env file is rejected.
        let conflict_out = format!(
            "Type=notify\nEnvironmentFiles={} (ignore_errors=no) {} (ignore_errors=yes)\n",
            env_a.display(),
            env_b.display()
        );
        assert!(verify_systemctl_show_output(&conflict_out, &env_a).is_err());

        let repeated = format!(
            "Type=notify\nEnvironmentFiles={0} (ignore_errors=no) {0} (ignore_errors=yes)\n",
            env_b.display()
        );
        assert!(verify_systemctl_show_output(&repeated, &env_b).is_err());

        // Type=simple is rejected.
        let wrong_type = format!(
            "Type=simple\nEnvironmentFiles={} (ignore_errors=no)\n",
            env_a.display()
        );
        assert!(verify_systemctl_show_output(&wrong_type, &env_a).is_err());

        // Empty EnvironmentFiles= is rejected.
        assert!(verify_systemctl_show_output("Type=notify\nEnvironmentFiles=\n", &env_a).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
