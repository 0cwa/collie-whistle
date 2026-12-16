//! Inherited TCP listener file descriptor (`WHISTLE_LISTEN_FD`) support on Unix.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

extern "C" {
    fn dup(oldfd: std::ffi::c_int) -> std::ffi::c_int;
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Duplicates `fd` without `FD_CLOEXEC` so a spawned child inherits it.
fn dup_inheritable(fd: RawFd) -> OwnedFd {
    // SAFETY: `fd` is an open descriptor owned by the caller for the duration of the call.
    let new_fd = unsafe { dup(fd) };
    assert!(
        new_fd >= 0,
        "dup({fd}) failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `dup` returned a newly allocated, owned file descriptor.
    unsafe { OwnedFd::from_raw_fd(new_fd) }
}

fn http_request(addr: SocketAddr, req: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(req.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let (head, body) = out.split_once("\r\n\r\n").expect("missing HTTP header end");
    let status = head.split(' ').nth(1).unwrap().parse::<u16>().unwrap();
    (status, body.to_string())
}

#[test]
fn inherited_listener_fd_serves_health_and_authenticated_subscription() {
    let token = "tk_listen_fd_test_token";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let inherited = dup_inheritable(listener.as_raw_fd());
    let fd_num = inherited.as_raw_fd();

    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_collie-whistle"))
            .env("WHISTLE_LISTEN_FD", fd_num.to_string())
            // Intentionally invalid/unused address to prove WHISTLE_LISTEN is skipped.
            .env("WHISTLE_LISTEN", "127.0.0.1:1")
            .env("WHISTLE_TOKEN", token)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    // Close the parent's copies so only the child owns the listening socket.
    drop(inherited);
    drop(listener);

    let mut stderr = BufReader::new(child.0.stderr.take().unwrap());
    let mut first = String::new();
    stderr.read_line(&mut first).unwrap();
    assert!(
        first.contains("listening")
            && first.contains(&addr.to_string())
            && first.contains(&format!("fd {fd_num}")),
        "unexpected startup log: {first:?}"
    );

    let (st, body) = http_request(addr, "GET /v1/health HTTP/1.0\r\n\r\n");
    assert_eq!(st, 200);
    assert!(body.contains("\"healthy\":true"), "{body}");

    let payload = "from-inherited-fd";
    let (st, _) = http_request(
        addr,
        &format!(
            "POST /upfd?up=1 HTTP/1.0\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        ),
    );
    assert_eq!(st, 200);

    // Anonymous subscription is refused when WHISTLE_TOKEN is set.
    let (st, _) = http_request(addr, "GET /upfd/json?poll=1 HTTP/1.0\r\n\r\n");
    assert_eq!(st, 403);

    // Authenticated subscription receives the published message.
    let (st, body) = http_request(
        addr,
        &format!("GET /upfd/json?poll=1 HTTP/1.0\r\nAuthorization: Bearer {token}\r\n\r\n"),
    );
    assert_eq!(st, 200);
    assert!(body.contains(payload), "{body}");
}

#[test]
fn invalid_listen_fd_fails_fast() {
    for bad in ["", "not-a-fd", "-3", "+3", "99999999999999999999"] {
        let out = Command::new(env!("CARGO_BIN_EXE_collie-whistle"))
            .env("WHISTLE_LISTEN_FD", bad)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "input={bad:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("WHISTLE_LISTEN_FD"),
            "input={bad:?}, stderr={stderr:?}"
        );
    }

    // Closed file descriptor fails fast with exit 1.
    let closed_fd = i32::MAX.to_string();
    let out = Command::new(env!("CARGO_BIN_EXE_collie-whistle"))
        .env("WHISTLE_LISTEN_FD", &closed_fd)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!("WHISTLE_LISTEN_FD={closed_fd}")),
        "{stderr:?}"
    );

    // Non-socket fd (stderr pipe) fails fast and still prints the error to stderr.
    let out = Command::new(env!("CARGO_BIN_EXE_collie-whistle"))
        .env("WHISTLE_LISTEN_FD", "2")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("WHISTLE_LISTEN_FD=2"),
        "expected stderr error for non-socket fd 2, got {stderr:?}"
    );
}
