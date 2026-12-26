use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;

pub const MAX_SECRET_FILE_BYTES: usize = 4096;

pub fn strip_single_trailing_newline(s: &str) -> &str {
    if let Some(stripped) = s.strip_suffix("\r\n") {
        stripped
    } else if let Some(stripped) = s.strip_suffix('\n') {
        stripped
    } else {
        s
    }
}

fn open_secret_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Open non-blocking so opening a FIFO cannot block before the `fstat` regular-file check.
        opts.custom_flags(libc::O_NONBLOCK);
    }
    opts.open(path)
}

fn read_secret_file(var_name: &str, path_os: &OsStr) -> Result<String, String> {
    if path_os.is_empty() {
        return Err(format!("cannot use {var_name}: path is empty"));
    }
    let path = Path::new(path_os);
    let file =
        open_secret_file(path).map_err(|e| format!("cannot open {var_name} ({path:?}): {e}"))?;
    let opened_meta = file
        .metadata()
        .map_err(|e| format!("cannot stat {var_name} ({path:?}): {e}"))?;
    if !opened_meta.is_file() {
        return Err(format!(
            "cannot use {var_name} ({path:?}): not a regular file"
        ));
    }
    let mut buf = Vec::new();
    file.take((MAX_SECRET_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read {var_name} ({path:?}): {e}"))?;
    if buf.len() > MAX_SECRET_FILE_BYTES {
        return Err(format!(
            "cannot use {var_name} ({path:?}): exceeds {MAX_SECRET_FILE_BYTES} bytes"
        ));
    }
    let raw = String::from_utf8(buf)
        .map_err(|_| format!("cannot use {var_name}: file is not valid UTF-8"))?;
    Ok(strip_single_trailing_newline(&raw).to_string())
}

/// Reads `WHISTLE_TOKEN` or `WHISTLE_TOKEN_FILE`. Errors never include the token value.
pub fn load_token() -> Result<Option<collie_whistle::Token>, String> {
    let env_val = std::env::var_os("WHISTLE_TOKEN");
    let file_val = std::env::var_os("WHISTLE_TOKEN_FILE");
    match (env_val, file_val) {
        (Some(_), Some(_)) => {
            Err("cannot set both WHISTLE_TOKEN and WHISTLE_TOKEN_FILE".to_string())
        }
        (Some(v), None) => {
            let s = v
                .to_str()
                .ok_or_else(|| "cannot use WHISTLE_TOKEN: it is not valid UTF-8".to_string())?;
            s.parse::<collie_whistle::Token>()
                .map(Some)
                .map_err(|why| format!("cannot use WHISTLE_TOKEN: {why}"))
        }
        (None, Some(path)) => {
            let raw = read_secret_file("WHISTLE_TOKEN_FILE", &path)?;
            raw.parse::<collie_whistle::Token>()
                .map(Some)
                .map_err(|why| format!("cannot use WHISTLE_TOKEN_FILE: {why}"))
        }
        (None, None) => Ok(None),
    }
}

/// Reads `WHISTLE_BACKUP_TUNNEL` or `WHISTLE_BACKUP_TUNNEL_FILE`. Errors never include the secret value.
pub fn load_backup_tunnel() -> Result<Option<String>, String> {
    let env_val = std::env::var_os("WHISTLE_BACKUP_TUNNEL");
    let file_val = std::env::var_os("WHISTLE_BACKUP_TUNNEL_FILE");
    match (env_val, file_val) {
        (Some(_), Some(_)) => {
            Err("cannot set both WHISTLE_BACKUP_TUNNEL and WHISTLE_BACKUP_TUNNEL_FILE".to_string())
        }
        (Some(v), None) => {
            let s = v.to_str().ok_or_else(|| {
                "cannot use WHISTLE_BACKUP_TUNNEL: it is not valid UTF-8".to_string()
            })?;
            if s.is_empty() {
                return Err("cannot use WHISTLE_BACKUP_TUNNEL: value is empty".to_string());
            }
            Ok(Some(s.to_string()))
        }
        (None, Some(path)) => {
            let raw = read_secret_file("WHISTLE_BACKUP_TUNNEL_FILE", &path)?;
            if raw.is_empty() {
                return Err("cannot use WHISTLE_BACKUP_TUNNEL_FILE: value is empty".to_string());
            }
            Ok(Some(raw))
        }
        (None, None) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "collie-whistle-secrets-{label}-{}",
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn strip_single_trailing_newline_only_strips_one() {
        assert_eq!(strip_single_trailing_newline("abc"), "abc");
        assert_eq!(strip_single_trailing_newline("abc\n"), "abc");
        assert_eq!(strip_single_trailing_newline("abc\r\n"), "abc");
        assert_eq!(strip_single_trailing_newline("abc\n\n"), "abc\n");
        assert_eq!(strip_single_trailing_newline("abc \n"), "abc ");
        assert_eq!(strip_single_trailing_newline("abc "), "abc ");
    }

    #[test]
    fn read_secret_file_valid_and_rejections() {
        let dir = TempDir::new("test");
        let token_path = dir.0.join("token");
        std::fs::write(&token_path, "secret-value\r\n").unwrap();
        assert_eq!(
            read_secret_file("WHISTLE_TOKEN_FILE", token_path.as_os_str()).unwrap(),
            "secret-value"
        );

        #[cfg(unix)]
        {
            let link_path = dir.0.join("token-link");
            std::os::unix::fs::symlink(&token_path, &link_path).unwrap();
            assert_eq!(
                read_secret_file("WHISTLE_TOKEN_FILE", link_path.as_os_str()).unwrap(),
                "secret-value"
            );
        }

        // Directory is rejected.
        assert!(read_secret_file("WHISTLE_TOKEN_FILE", dir.0.as_os_str()).is_err());

        // Oversized file is rejected.
        let big_path = dir.0.join("big");
        std::fs::write(&big_path, vec![b'a'; MAX_SECRET_FILE_BYTES + 1]).unwrap();
        let err = read_secret_file("WHISTLE_TOKEN_FILE", big_path.as_os_str()).unwrap_err();
        assert!(err.contains("exceeds"), "{err}");

        // Invalid UTF-8 is rejected.
        let bin_path = dir.0.join("bin");
        std::fs::write(&bin_path, [0xff, 0xfe]).unwrap();
        let err = read_secret_file("WHISTLE_TOKEN_FILE", bin_path.as_os_str()).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");

        // FIFO is rejected without blocking.
        #[cfg(unix)]
        {
            let fifo_path = dir.0.join("fifo");
            let c_fifo = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            let err = read_secret_file("WHISTLE_TOKEN_FILE", fifo_path.as_os_str()).unwrap_err();
            assert!(err.contains("not a regular file"), "{err}");
        }
    }
}
