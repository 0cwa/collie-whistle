use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_collie-whistle")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "collie-whistle-it-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn wait_for_listening(child: &mut Child) -> String {
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    assert!(
        line.contains("listening"),
        "unexpected startup line: {line:?}"
    );
    line
}

fn http_status(addr: &str, req: &str) -> u16 {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(req.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out.split(' ').nth(1).unwrap().parse().unwrap()
}

#[test]
fn cli_help_version_and_unknown_flags() {
    for flag in ["-h", "--help"] {
        let out = Command::new(bin()).arg(flag).output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("serve") && stdout.contains("health") && stdout.contains("init"));
    }

    for flag in ["-V", "--version"] {
        let out = Command::new(bin()).arg(flag).output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.trim().starts_with("collie-whistle "),
            "unexpected version output: {stdout:?}"
        );
    }

    for bad in ["unknown-subcmd", "--unknown-flag"] {
        let out = Command::new(bin()).arg(bad).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "arg={bad:?}");
        assert!(!out.stderr.is_empty());
    }
}

#[test]
fn token_file_and_backup_tunnel_file_validation_and_conflicts() {
    let dir = TempDir::new("secrets");
    let secret = "tk_file_secret_0123456789abcdef";
    let token_path = dir.path().join("token");
    fs::write(&token_path, format!("{secret}\r\n")).unwrap();

    // Conflict: both WHISTLE_TOKEN and WHISTLE_TOKEN_FILE set -> exit 2, never print token.
    let out = Command::new(bin())
        .env("WHISTLE_TOKEN", secret)
        .env("WHISTLE_TOKEN_FILE", &token_path)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("WHISTLE_TOKEN") && !stderr.contains(secret),
        "{stderr:?}"
    );

    // Conflict: both WHISTLE_BACKUP_TUNNEL and WHISTLE_BACKUP_TUNNEL_FILE set -> exit 2.
    let tunnel_key = "ab".repeat(32);
    let tunnel_path = dir.path().join("tunnel");
    fs::write(&tunnel_path, format!("{tunnel_key}\n")).unwrap();
    let out = Command::new(bin())
        .env("WHISTLE_BACKUP_TUNNEL", &tunnel_key)
        .env("WHISTLE_BACKUP_TUNNEL_FILE", &tunnel_path)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("WHISTLE_BACKUP_TUNNEL") && !stderr.contains(&tunnel_key),
        "{stderr:?}"
    );

    // Missing token file -> exit 2.
    let missing = dir.path().join("missing-token");
    let out = Command::new(bin())
        .env("WHISTLE_TOKEN_FILE", &missing)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    // Invalid token file (trailing space is not stripped) -> exit 2 without echoing secret.
    let bad_token = dir.path().join("bad-token");
    fs::write(&bad_token, "leaky-bad-secret \n").unwrap();
    let out = Command::new(bin())
        .env("WHISTLE_TOKEN_FILE", &bad_token)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("leaky-bad-secret"), "{stderr:?}");

    // Empty backup tunnel file -> exit 2.
    let empty_tunnel = dir.path().join("empty-tunnel");
    fs::write(&empty_tunnel, "\n").unwrap();
    let out = Command::new(bin())
        .env("WHISTLE_BACKUP_TUNNEL_FILE", &empty_tunnel)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    // Invalid backup tunnel key in file -> non-zero, never echoes secret.
    let bad_tunnel = dir.path().join("bad-tunnel");
    fs::write(&bad_tunnel, "not-a-valid-64-hex-tunnel-key-secret\n").unwrap();
    let port = free_port();
    let out = Command::new(bin())
        .env("WHISTLE_LISTEN", format!("127.0.0.1:{port}"))
        .env("WHISTLE_BACKUP_TUNNEL_FILE", &bad_tunnel)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("not-a-valid-64-hex-tunnel-key-secret"),
        "{stderr:?}"
    );

    // Valid WHISTLE_TOKEN_FILE + WHISTLE_BACKUP_TUNNEL_FILE works end-to-end.
    #[cfg(unix)]
    let token_arg = {
        let link = dir.path().join("token-symlink");
        std::os::unix::fs::symlink(&token_path, &link).unwrap();
        link
    };
    #[cfg(not(unix))]
    let token_arg = token_path.clone();

    let port = free_port();
    let addr = format!("127.0.0.1:{port}");
    let mut child = ChildGuard(
        Command::new(bin())
            .arg("serve")
            .env("WHISTLE_LISTEN", &addr)
            .env("WHISTLE_TOKEN_FILE", &token_arg)
            .env("WHISTLE_BACKUP_TUNNEL_FILE", &tunnel_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let startup = wait_for_listening(&mut child.0);
    assert!(!startup.contains(secret));
    assert!(!startup.contains(&tunnel_key));

    assert_eq!(
        http_status(&addr, "GET /tfile/json?poll=1 HTTP/1.0\r\n\r\n"),
        403
    );
    assert_eq!(
        http_status(
            &addr,
            &format!("GET /tfile/json?poll=1 HTTP/1.0\r\nAuthorization: Bearer {secret}\r\n\r\n")
        ),
        200
    );
}

#[test]
fn health_subcommand_probes_live_wildcard_and_unreachable() {
    let port = free_port();
    let mut child = ChildGuard(
        Command::new(bin())
            .env("WHISTLE_LISTEN", format!("0.0.0.0:{port}"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_listening(&mut child.0);

    // Explicit --url
    let out = Command::new(bin())
        .args([
            "health",
            "--url",
            &format!("http://127.0.0.1:{port}/v1/health"),
            "--timeout-secs",
            "3",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Derived from WHISTLE_LISTEN=0.0.0.0:<port> -> 127.0.0.1:<port>
    let out = Command::new(bin())
        .arg("health")
        .env("WHISTLE_LISTEN", format!("0.0.0.0:{port}"))
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Unreachable port -> exit 1
    let dead_port = free_port();
    let out = Command::new(bin())
        .args([
            "health",
            "--url",
            &format!("http://127.0.0.1:{dead_port}/v1/health"),
            "--timeout-secs",
            "1",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));

    // Non-http URL -> exit 2
    let out = Command::new(bin())
        .args(["health", "--url", "https://127.0.0.1:8080/v1/health"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    // Bad timeout -> exit 2
    let out = Command::new(bin())
        .args(["health", "--timeout-secs", "0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn init_flag_validation_fails_closed() {
    let dir = TempDir::new("init-flags");
    // --enable without --systemd-user -> exit 2
    let out = Command::new(bin())
        .args(["init", "--config-dir"])
        .arg(dir.path().join("cfg"))
        .arg("--enable")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    // --no-verify without --enable -> exit 2
    let out = Command::new(bin())
        .args(["init", "--config-dir"])
        .arg(dir.path().join("cfg"))
        .arg("--no-verify")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    // Invalid --listen -> exit 2
    let out = Command::new(bin())
        .args(["init", "--config-dir"])
        .arg(dir.path().join("cfg"))
        .args(["--listen", "not-an-addr"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[cfg(unix)]
#[test]
fn init_creates_secure_files_is_idempotent_and_refuses_symlinks() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("init-unix");
    let xdg = dir.path().join("xdg");
    let cfg_dir = dir.path().join("cfg dir");
    let port = free_port();
    let listen = format!("127.0.0.1:{port}");

    let out = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&cfg_dir)
        .args(["--listen", &listen, "--systemd-user"])
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let dir_mode = fs::symlink_metadata(&cfg_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);

    let token_path = cfg_dir.join("token");
    let env_path = cfg_dir.join("env");
    let unit_path = xdg.join("systemd/user/collie-whistle.service");

    assert_eq!(
        fs::symlink_metadata(&token_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::symlink_metadata(&env_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let token_raw = fs::read_to_string(&token_path).unwrap();
    assert_eq!(token_raw.len(), 65);
    let token_hex = token_raw.strip_suffix('\n').unwrap();
    assert_eq!(token_hex.len(), 64);
    assert!(token_hex
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains(token_hex), "token leaked in stdout");
    assert!(!stderr.contains(token_hex), "token leaked in stderr");

    let env_raw = fs::read_to_string(&env_path).unwrap();
    assert_eq!(
        env_raw,
        format!(
            "WHISTLE_LISTEN={listen}\nWHISTLE_TOKEN_FILE={}\n",
            token_path.display()
        )
    );

    let unit_raw = fs::read_to_string(&unit_path).unwrap();
    assert!(unit_raw.contains("Type=simple\n"));
    assert!(unit_raw.contains(&format!("EnvironmentFile={}\n", env_path.display())));
    assert!(unit_raw.contains("ExecStart=\""));
    assert!(unit_raw.contains("UMask=0077\n"));
    assert!(unit_raw.contains("NoNewPrivileges=yes\n"));
    assert!(unit_raw.contains("MemoryMax=256M\n"));
    assert!(unit_raw.contains("TasksMax=64\n"));
    assert!(unit_raw.contains("WantedBy=default.target\n"));

    // Idempotent re-run preserves existing token, env, and unit.
    fs::write(&env_path, format!("{env_raw}# user comment\n")).unwrap();
    let out2 = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&cfg_dir)
        .args(["--listen", "127.0.0.1:9999", "--systemd-user"])
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(0));
    assert_eq!(fs::read_to_string(&token_path).unwrap(), token_raw);
    assert_eq!(
        fs::read_to_string(&env_path).unwrap(),
        format!("{env_raw}# user comment\n")
    );
    assert_eq!(fs::read_to_string(&unit_path).unwrap(), unit_raw);

    // Symlink refusal for config dir, token, and unit.
    let target_file = dir.path().join("decoy");
    fs::write(&target_file, "decoy").unwrap();

    let sym_cfg = dir.path().join("sym-cfg");
    std::os::unix::fs::symlink(dir.path(), &sym_cfg).unwrap();
    let out_sym_dir = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&sym_cfg)
        .output()
        .unwrap();
    assert!(!out_sym_dir.status.success());

    let cfg_sym_tok = dir.path().join("cfg-sym-tok");
    fs::create_dir_all(&cfg_sym_tok).unwrap();
    std::os::unix::fs::symlink(&target_file, cfg_sym_tok.join("token")).unwrap();
    let out_sym_tok = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&cfg_sym_tok)
        .output()
        .unwrap();
    assert!(!out_sym_tok.status.success());
    assert_eq!(fs::read_to_string(&target_file).unwrap(), "decoy");
}
