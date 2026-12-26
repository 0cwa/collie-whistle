mod health;
mod init;
mod secrets;

use std::ffi::OsString;
use std::time::Duration;

use collie_whistle::Config;

fn print_usage() {
    println!(
        "\
Usage: collie-whistle [COMMAND]

Commands:
  serve     Run the UnifiedPush server (default)
  health    Probe the HTTP /v1/health endpoint
  init      Initialize config directory, token, env, and optional systemd user unit

Options:
  -h, --help       Print help
  -V, --version    Print version"
    );
}

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    match std::env::var(name) {
        Ok(v) => v.parse().unwrap_or_else(|_| {
            eprintln!("collie-whistle: cannot parse {name}={v:?}");
            std::process::exit(2)
        }),
        Err(_) => default,
    }
}

/// Reads `WHISTLE_TOKEN` or `WHISTLE_TOKEN_FILE`. Unlike [`env`], an error never prints the value.
fn token() -> Option<collie_whistle::Token> {
    secrets::load_token().unwrap_or_else(|why| {
        eprintln!("collie-whistle: {why}");
        std::process::exit(2)
    })
}

/// Reads `WHISTLE_BACKUP_TUNNEL` or `WHISTLE_BACKUP_TUNNEL_FILE`. Never prints the secret value.
fn backup_tunnel() -> Option<String> {
    secrets::load_backup_tunnel().unwrap_or_else(|why| {
        eprintln!("collie-whistle: {why}");
        std::process::exit(2)
    })
}

#[cfg(unix)]
fn parse_listen_fd(value: &std::ffi::OsStr) -> Result<std::os::unix::io::RawFd, String> {
    let s = value
        .to_str()
        .ok_or_else(|| "it is not valid UTF-8".to_string())?;
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "expected a non-negative file descriptor, got {s:?}"
        ));
    }
    s.parse::<std::os::unix::io::RawFd>()
        .map_err(|_| format!("file descriptor out of range: {s:?}"))
}

#[cfg(unix)]
fn validate_listening_tcp_fd(fd: std::os::unix::io::RawFd) -> std::io::Result<()> {
    let mut sock_type: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `sock_type` is valid for `len` bytes.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut sock_type as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if sock_type != libc::SOCK_STREAM {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "descriptor is not a TCP stream socket",
        ));
    }

    let mut accept_conn: libc::c_int = 0;
    let mut accept_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `accept_conn` is valid for `accept_len` bytes.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ACCEPTCONN,
            (&mut accept_conn as *mut libc::c_int).cast(),
            &mut accept_len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if accept_conn == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "descriptor is not a listening socket",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn listener_from_fd(
    fd: std::os::unix::io::RawFd,
) -> std::io::Result<(tokio::net::TcpListener, std::net::SocketAddr)> {
    use std::mem::ManuallyDrop;
    use std::os::unix::io::FromRawFd;

    // Validate socket type and listening state BEFORE taking ownership so a
    // bad fd (stderr, a UDP socket, or a connected TCP socket) is never closed.
    validate_listening_tcp_fd(fd)?;

    // SAFETY: `validate_listening_tcp_fd` confirmed `fd` is a listening
    // stream socket; `local_addr()` verifies it is an IP socket before we take
    // ownership.
    let std_listener = ManuallyDrop::new(unsafe { std::net::TcpListener::from_raw_fd(fd) });
    let addr = std_listener.local_addr()?;
    std_listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(ManuallyDrop::into_inner(std_listener))?;
    Ok((listener, addr))
}

async fn bind_listener() -> (tokio::net::TcpListener, String) {
    if let Some(raw_fd) = std::env::var_os("WHISTLE_LISTEN_FD") {
        #[cfg(unix)]
        {
            let fd = parse_listen_fd(&raw_fd).unwrap_or_else(|why| {
                eprintln!("collie-whistle: cannot parse WHISTLE_LISTEN_FD: {why}");
                std::process::exit(2)
            });
            let (listener, addr) = listener_from_fd(fd).unwrap_or_else(|e| {
                eprintln!("collie-whistle: cannot use WHISTLE_LISTEN_FD={fd}: {e}");
                std::process::exit(1)
            });
            return (listener, format!("{addr} (fd {fd})"));
        }
        #[cfg(not(unix))]
        {
            let _ = raw_fd;
            eprintln!("collie-whistle: WHISTLE_LISTEN_FD is only supported on Unix");
            std::process::exit(2);
        }
    }
    let listen: String = env("WHISTLE_LISTEN", "127.0.0.1:8080".to_string());
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .unwrap_or_else(|e| {
            eprintln!("collie-whistle: cannot listen on {listen}: {e}");
            std::process::exit(1)
        });
    (listener, listen)
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.is_empty() {
        serve_main();
        return;
    }

    let Some(cmd) = args[0].to_str() else {
        eprintln!("collie-whistle: command is not valid UTF-8");
        std::process::exit(2);
    };

    match cmd {
        "-h" | "--help" => {
            print_usage();
        }
        "-V" | "--version" => {
            println!("collie-whistle {}", env!("CARGO_PKG_VERSION"));
        }
        "serve" => {
            if args.len() > 1 {
                match args[1].to_str() {
                    Some("-h" | "--help") if args.len() == 2 => print_usage(),
                    Some(other) => {
                        eprintln!("collie-whistle serve: unknown argument {other:?}");
                        std::process::exit(2);
                    }
                    None => {
                        eprintln!("collie-whistle serve: argument is not valid UTF-8");
                        std::process::exit(2);
                    }
                }
            } else {
                serve_main();
            }
        }
        "health" => {
            std::process::exit(health::run(&args[1..]));
        }
        "init" => {
            std::process::exit(init::run(&args[1..]));
        }
        other => {
            eprintln!("collie-whistle: unknown command or option {other:?}");
            eprintln!("Try 'collie-whistle --help' for usage.");
            std::process::exit(2);
        }
    }
}

fn serve_main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| {
            eprintln!("collie-whistle: cannot start runtime: {e}");
            std::process::exit(1);
        });
    rt.block_on(serve_async());
}

async fn serve_async() {
    let d = Config::default();
    let config = Config {
        max_messages: env("WHISTLE_MAX_MESSAGES", d.max_messages),
        max_per_topic: env("WHISTLE_MAX_PER_TOPIC", d.max_per_topic),
        max_live_topics: env("WHISTLE_MAX_LIVE_TOPICS", d.max_live_topics),
        max_subscribers_per_topic: env(
            "WHISTLE_MAX_SUBSCRIBERS_PER_TOPIC",
            d.max_subscribers_per_topic,
        ),
        publish_rate: env("WHISTLE_PUBLISH_RATE", d.publish_rate),
        topic_publish_rate: env("WHISTLE_TOPIC_PUBLISH_RATE", d.topic_publish_rate),
        subscribe_rate: env("WHISTLE_SUBSCRIBE_RATE", d.subscribe_rate),
        max_connections: env("WHISTLE_MAX_CONNECTIONS", d.max_connections),
        cache_duration: Duration::from_secs(env(
            "WHISTLE_CACHE_SECONDS",
            d.cache_duration.as_secs(),
        )),
        keepalive: Duration::from_secs(
            env("WHISTLE_KEEPALIVE_SECONDS", d.keepalive.as_secs()).max(1),
        ),
        token: token(),
        ..d
    };
    let backup = backup_tunnel();
    let (listener, listen) = bind_listener().await;
    eprintln!("collie-whistle: listening on {listen}");
    tokio::select! {
        r = collie_whistle::serve_with_backup_on_ready(listener, config, backup, notify_ready) => {
            if let Err(e) = r {
                eprintln!("collie-whistle: {e}");
                std::process::exit(1);
            }
        }
        _ = shutdown_signal() => {}
    }
}

#[cfg(unix)]
fn notify_ready() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixDatagram;

    let Some(socket_os) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    if socket_os.is_empty() {
        return;
    }
    let sock = match UnixDatagram::unbound() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("collie-whistle: warning: cannot create notify socket: {e}");
            return;
        }
    };
    let bytes = socket_os.as_bytes();
    let res = if let Some(abstract_name) = bytes.strip_prefix(b"@") {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            #[cfg(target_os = "android")]
            use std::os::android::net::SocketAddrExt;
            #[cfg(target_os = "linux")]
            use std::os::linux::net::SocketAddrExt;
            match std::os::unix::net::SocketAddr::from_abstract_name(abstract_name) {
                Ok(addr) => sock.send_to_addr(b"READY=1\n", &addr),
                Err(e) => Err(e),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = abstract_name;
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "abstract unix sockets are only supported on Linux",
            ))
        }
    } else {
        sock.send_to(b"READY=1\n", std::path::Path::new(&socket_os))
    };
    if let Err(e) = res {
        eprintln!("collie-whistle: warning: cannot send READY=1 to NOTIFY_SOCKET: {e}");
    }
}

#[cfg(not(unix))]
fn notify_ready() {}

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::IntoRawFd;

    use super::{listener_from_fd, parse_listen_fd};

    #[test]
    fn parse_listen_fd_accepts_non_negative_integers() {
        assert_eq!(parse_listen_fd(OsStr::new("0")).unwrap(), 0);
        assert_eq!(parse_listen_fd(OsStr::new("3")).unwrap(), 3);
        assert_eq!(parse_listen_fd(OsStr::new("42")).unwrap(), 42);
    }

    #[test]
    fn parse_listen_fd_rejects_invalid_values() {
        for bad in ["", "-1", "+3", " 3", "3 ", "abc", "99999999999999999999"] {
            assert!(
                parse_listen_fd(OsStr::new(bad)).is_err(),
                "expected error for {bad:?}"
            );
        }
        assert!(parse_listen_fd(OsStr::from_bytes(&[0xff])).is_err());
    }

    #[tokio::test]
    async fn listener_from_fd_wraps_bound_socket_and_rejects_bad_fd() {
        use std::os::unix::io::AsRawFd;

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let expected_addr = std_listener.local_addr().unwrap();
        let fd = std_listener.into_raw_fd();

        let (listener, addr) = listener_from_fd(fd).unwrap();
        assert_eq!(addr, expected_addr);
        assert_eq!(listener.local_addr().unwrap(), expected_addr);

        // Reject UDP socket without closing it.
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(listener_from_fd(udp.as_raw_fd()).is_err());
        assert!(udp.local_addr().is_ok());

        // Reject connected (non-listening) TCP socket without closing it.
        let client = std::net::TcpStream::connect(expected_addr).unwrap();
        assert!(listener_from_fd(client.as_raw_fd()).is_err());
        assert!(client.local_addr().is_ok());
        drop(client);
        drop(listener);

        assert!(listener_from_fd(i32::MAX).is_err());
    }
}

/// Resolves on Ctrl-C or, on Unix, SIGTERM, so the process can exit cleanly under a supervisor.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
