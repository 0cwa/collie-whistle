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
fn init_creates_secure_files_is_idempotent_and_refuses_symlinks_and_unsafe_dirs() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("init-unix");
    let xdg = dir.path().join("xdg");
    let cfg_dir = dir.path().join("cfg");
    let port = free_port();
    let listen = format!("127.0.0.1:{port}");

    // Unsafe characters (whitespace, glob, backslash, quotes) in --config-dir fail early when --systemd-user is set.
    for bad_name in ["cfg dir", "cfg*dir", "cfg\\dir", "cfg\"dir"] {
        let bad_dir = dir.path().join(bad_name);
        let out_bad = Command::new(bin())
            .arg("init")
            .arg("--config-dir")
            .arg(&bad_dir)
            .arg("--systemd-user")
            .env("XDG_CONFIG_HOME", &xdg)
            .output()
            .unwrap();
        assert_eq!(out_bad.status.code(), Some(2), "name={bad_name:?}");
        assert!(!bad_dir.exists(), "must not create {bad_dir:?}");
    }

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
    let unit_mode = fs::symlink_metadata(&unit_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(unit_mode & 0o600, 0o600);
    assert_eq!(unit_mode & 0o133, 0);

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
    assert_eq!(env_raw, format!("WHISTLE_LISTEN={listen}\n"));

    let unit_raw = fs::read_to_string(&unit_path).unwrap();
    assert!(unit_raw.contains(&format!(
        "Environment=\"WHISTLE_TOKEN_FILE={}\"\n",
        token_path.display()
    )));
    assert!(unit_raw.contains(&format!("EnvironmentFile={}\n", env_path.display())));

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

    // Existing unit with mismatched EnvironmentFile= fails closed before running systemctl.
    let other_cfg = dir.path().join("other-cfg");
    let fake_bin = dir.path().join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let marker = dir.path().join("systemctl-ran");
    let fake_systemctl = fake_bin.join("systemctl");
    fs::write(
        &fake_systemctl,
        format!(
            "#!/bin/sh\nmarker='{}'\n: > \"$marker\"\nexit 0\n",
            marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_systemctl, fs::Permissions::from_mode(0o755)).unwrap();
    let out_mismatch = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&other_cfg)
        .args(["--systemd-user", "--enable", "--no-verify"])
        .env("XDG_CONFIG_HOME", &xdg)
        .env("PATH", &fake_bin)
        .output()
        .unwrap();
    assert!(!out_mismatch.status.success());
    let mismatch_stderr = String::from_utf8_lossy(&out_mismatch.stderr);
    assert!(
        mismatch_stderr.contains("EnvironmentFile=") && mismatch_stderr.contains("does not match"),
        "unexpected mismatch diagnostic: {mismatch_stderr:?}"
    );
    assert!(
        !marker.exists(),
        "systemctl must not run on EnvironmentFile mismatch"
    );

    // Existing 0755 directory is refused without chmodding it.
    let open_dir = dir.path().join("open-dir");
    fs::create_dir_all(&open_dir).unwrap();
    fs::set_permissions(&open_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let out_open = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&open_dir)
        .output()
        .unwrap();
    assert!(!out_open.status.success());
    assert_eq!(
        fs::symlink_metadata(&open_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );

    // Symlink refusal for config dir and token.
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
    fs::set_permissions(&cfg_sym_tok, fs::Permissions::from_mode(0o700)).unwrap();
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

#[cfg(unix)]
#[test]
fn init_allows_spaces_without_systemd_reruns_0500_dir_and_validates_unit_type_and_show() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("init-edge");

    // 1. Plain init without --systemd-user allows spaces in --config-dir.
    let spaced_cfg = dir.path().join("cfg with spaces");
    let out_space = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&spaced_cfg)
        .args(["--listen", "127.0.0.1:8080"])
        .output()
        .unwrap();
    assert_eq!(
        out_space.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out_space.stderr)
    );
    let token_before = fs::read_to_string(spaced_cfg.join("token")).unwrap();
    let env_before = fs::read_to_string(spaced_cfg.join("env")).unwrap();

    // 2. Re-running init on an already-initialized 0500 owned directory succeeds without writing.
    fs::set_permissions(&spaced_cfg, fs::Permissions::from_mode(0o500)).unwrap();
    let out_0500 = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&spaced_cfg)
        .output()
        .unwrap();
    // Restore 0700 so TempDir::drop can remove the directory cleanly.
    let _ = fs::set_permissions(&spaced_cfg, fs::Permissions::from_mode(0o700));
    assert_eq!(
        out_0500.status.code(),
        Some(0),
        "0500 rerun failed: {}",
        String::from_utf8_lossy(&out_0500.stderr)
    );
    assert_eq!(
        fs::read_to_string(spaced_cfg.join("token")).unwrap(),
        token_before
    );
    assert_eq!(
        fs::read_to_string(spaced_cfg.join("env")).unwrap(),
        env_before
    );

    // 3. Existing unit with Type=simple is refused on --enable before systemctl runs.
    let xdg = dir.path().join("xdg");
    let cfg_dir = dir.path().join("cfg");
    let out_init = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&cfg_dir)
        .output()
        .unwrap();
    assert_eq!(out_init.status.code(), Some(0));
    let env_path = cfg_dir.join("env");
    let unit_dir = xdg.join("systemd/user");
    fs::create_dir_all(&unit_dir).unwrap();
    let unit_path = unit_dir.join("collie-whistle.service");
    fs::write(
        &unit_path,
        format!(
            "[Service]\nType=simple\nEnvironmentFile={}\nExecStart=/bin/true\n",
            env_path.display()
        ),
    )
    .unwrap();

    let fake_bin = dir.path().join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let marker = dir.path().join("systemctl-ran");
    let fake_systemctl = fake_bin.join("systemctl");
    fs::write(
        &fake_systemctl,
        format!(
            "#!/bin/sh\nmarker='{}'\n: > \"$marker\"\nexit 0\n",
            marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_systemctl, fs::Permissions::from_mode(0o755)).unwrap();

    let out_simple = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&cfg_dir)
        .args(["--systemd-user", "--enable", "--no-verify"])
        .env("XDG_CONFIG_HOME", &xdg)
        .env("PATH", &fake_bin)
        .output()
        .unwrap();
    assert!(!out_simple.status.success());
    let simple_stderr = String::from_utf8_lossy(&out_simple.stderr);
    assert!(
        simple_stderr.contains("Type=\"simple\"") && simple_stderr.contains("notify"),
        "unexpected Type=simple diagnostic: {simple_stderr:?}"
    );
    assert!(
        !marker.exists(),
        "systemctl must not run when unit Type=simple"
    );

    // 4. Post-daemon-reload `systemctl --user show` blocks enable if effective Type/EnvironmentFiles drift.
    fs::write(
        &unit_path,
        format!(
            "[Service]\nType=notify\nEnvironmentFile={}\nExecStart=/bin/true\n",
            env_path.display()
        ),
    )
    .unwrap();
    let enable_marker = dir.path().join("systemctl-enabled");
    fs::write(
        &fake_systemctl,
        format!(
            "#!/bin/sh\nif [ \"$2\" = \"show\" ]; then\n  printf 'Type=simple\\nEnvironmentFiles=%s (ignore_errors=no)\\n' '{}'\n  exit 0\nfi\nif [ \"$2\" = \"enable\" ]; then\n  : > '{}'\nfi\nexit 0\n",
            env_path.display(),
            enable_marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_systemctl, fs::Permissions::from_mode(0o755)).unwrap();
    let out_show_bad = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&cfg_dir)
        .args(["--systemd-user", "--enable", "--no-verify"])
        .env("XDG_CONFIG_HOME", &xdg)
        .env("PATH", &fake_bin)
        .output()
        .unwrap();
    assert!(!out_show_bad.status.success());
    let show_bad_stderr = String::from_utf8_lossy(&out_show_bad.stderr);
    assert!(
        show_bad_stderr.contains("Type=\"simple\""),
        "unexpected show mismatch diagnostic: {show_bad_stderr:?}"
    );
    assert!(
        !enable_marker.exists(),
        "systemctl enable must not run when systemctl show reports Type=simple"
    );

    // Matching systemctl show allows enable to proceed.
    fs::write(
        &fake_systemctl,
        format!(
            "#!/bin/sh\nif [ \"$2\" = \"show\" ]; then\n  printf 'Type=notify\\nEnvironmentFiles=%s (ignore_errors=no)\\n' '{}'\n  exit 0\nfi\nif [ \"$2\" = \"enable\" ]; then\n  : > '{}'\nfi\nexit 0\n",
            env_path.display(),
            enable_marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_systemctl, fs::Permissions::from_mode(0o755)).unwrap();
    let out_show_ok = Command::new(bin())
        .arg("init")
        .arg("--config-dir")
        .arg(&cfg_dir)
        .args(["--systemd-user", "--enable", "--no-verify"])
        .env("XDG_CONFIG_HOME", &xdg)
        .env("PATH", &fake_bin)
        .output()
        .unwrap();
    assert_eq!(
        out_show_ok.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out_show_ok.stderr)
    );
    assert!(enable_marker.exists(), "systemctl enable should have run");
}

#[cfg(unix)]
#[test]
fn notify_socket_reports_ready_only_after_successful_bind() {
    use std::os::unix::net::UnixDatagram;

    let dir = TempDir::new("sd-notify");
    let sock1_path = dir.path().join("notify1.sock");
    let sock1 = UnixDatagram::bind(&sock1_path).unwrap();
    sock1
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let port = free_port();
    let listen = format!("127.0.0.1:{port}");
    let child1 = ChildGuard(
        Command::new(bin())
            .env("WHISTLE_LISTEN", &listen)
            .env("NOTIFY_SOCKET", &sock1_path)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    let mut buf = [0u8; 64];
    let n = sock1.recv(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"READY=1\n");

    let health_out = Command::new(bin())
        .args([
            "health",
            "--url",
            &format!("http://{listen}/v1/health"),
            "--timeout-secs",
            "3",
        ])
        .output()
        .unwrap();
    assert_eq!(health_out.status.code(), Some(0));

    // Occupied port: second instance must exit non-zero and send NO READY=1.
    let sock2_path = dir.path().join("notify2.sock");
    let sock2 = UnixDatagram::bind(&sock2_path).unwrap();
    sock2
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();

    let out2 = Command::new(bin())
        .env("WHISTLE_LISTEN", &listen)
        .env("NOTIFY_SOCKET", &sock2_path)
        .output()
        .unwrap();
    assert!(!out2.status.success());
    let err2 = sock2.recv(&mut buf).unwrap_err();
    assert!(
        matches!(
            err2.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        "unexpected notify socket error/data: {err2:?}"
    );
    drop(child1);
}
