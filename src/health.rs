use std::ffi::OsString;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const DEFAULT_TIMEOUT_SECS: u64 = 3;
pub const MAX_TIMEOUT_SECS: u64 = 60;
const MAX_RESPONSE_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthTarget {
    pub connect_host: String,
    pub port: u16,
    pub host_header: String,
    pub request_target: String,
}

pub fn print_usage() {
    println!(
        "\
Usage: collie-whistle health [--url <http://host:port/v1/health>] [--timeout-secs <n>]

Options:
  --url <url>           HTTP health endpoint URL (default: derived from WHISTLE_LISTEN)
  --timeout-secs <n>    Probe timeout in seconds, 1..={MAX_TIMEOUT_SECS} (default: {DEFAULT_TIMEOUT_SECS})
  -h, --help            Print help"
    );
}

pub fn run(args: &[OsString]) -> i32 {
    let mut url_arg: Option<String> = None;
    let mut timeout_secs: u64 = DEFAULT_TIMEOUT_SECS;

    let mut i = 0;
    while i < args.len() {
        let Some(arg) = args[i].to_str() else {
            eprintln!("collie-whistle health: argument is not valid UTF-8");
            return 2;
        };
        if arg == "-h" || arg == "--help" {
            print_usage();
            return 0;
        } else if arg == "--url" {
            i += 1;
            let Some(val) = args.get(i).and_then(|s| s.to_str()) else {
                eprintln!("collie-whistle health: --url requires a valid UTF-8 value");
                return 2;
            };
            url_arg = Some(val.to_string());
        } else if let Some(val) = arg.strip_prefix("--url=") {
            url_arg = Some(val.to_string());
        } else if arg == "--timeout-secs" {
            i += 1;
            let Some(val) = args.get(i).and_then(|s| s.to_str()) else {
                eprintln!("collie-whistle health: --timeout-secs requires a valid UTF-8 value");
                return 2;
            };
            match parse_timeout_secs(val) {
                Ok(n) => timeout_secs = n,
                Err(why) => {
                    eprintln!("collie-whistle health: {why}");
                    return 2;
                }
            }
        } else if let Some(val) = arg.strip_prefix("--timeout-secs=") {
            match parse_timeout_secs(val) {
                Ok(n) => timeout_secs = n,
                Err(why) => {
                    eprintln!("collie-whistle health: {why}");
                    return 2;
                }
            }
        } else {
            eprintln!("collie-whistle health: unknown argument {arg:?}");
            return 2;
        }
        i += 1;
    }

    let url = match url_arg {
        Some(u) => u,
        None => match default_health_url() {
            Ok(u) => u,
            Err(why) => {
                eprintln!("collie-whistle health: {why}");
                return 2;
            }
        },
    };

    let target = match parse_http_url(&url) {
        Ok(t) => t,
        Err(why) => {
            eprintln!("collie-whistle health: {why}");
            return 2;
        }
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("collie-whistle health: cannot start async runtime: {e}");
            return 1;
        }
    };

    let code = match rt.block_on(probe_target(&target, Duration::from_secs(timeout_secs))) {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("collie-whistle health: {why}");
            1
        }
    };
    rt.shutdown_background();
    code
}

fn parse_timeout_secs(raw: &str) -> Result<u64, String> {
    let n: u64 = raw
        .parse()
        .map_err(|_| format!("invalid --timeout-secs {raw:?}"))?;
    if n == 0 || n > MAX_TIMEOUT_SECS {
        return Err(format!(
            "--timeout-secs must be between 1 and {MAX_TIMEOUT_SECS}, got {n}"
        ));
    }
    Ok(n)
}

pub fn default_health_url() -> Result<String, String> {
    match std::env::var("WHISTLE_LISTEN") {
        Ok(v) => listen_to_health_url(&v),
        Err(std::env::VarError::NotPresent) => Ok("http://127.0.0.1:8080/v1/health".to_string()),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("cannot use WHISTLE_LISTEN: it is not valid UTF-8".to_string())
        }
    }
}

pub fn listen_to_health_url(listen: &str) -> Result<String, String> {
    let listen = listen.trim();
    if listen.is_empty() {
        return Err("WHISTLE_LISTEN is empty".to_string());
    }
    if let Ok(addr) = listen.parse::<SocketAddr>() {
        let mapped = match addr {
            SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, v4.port()))
            }
            SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, v6.port(), 0, 0))
            }
            other => other,
        };
        return Ok(format!("http://{mapped}/v1/health"));
    }
    if listen
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        || listen.contains(['/', '?', '#', '@'])
    {
        return Err(format!("invalid WHISTLE_LISTEN address {listen:?}"));
    }
    let mapped = if let Some(port) = listen.strip_prefix("0.0.0.0:") {
        format!("127.0.0.1:{port}")
    } else if let Some(port) = listen.strip_prefix("[::]:") {
        format!("[::1]:{port}")
    } else {
        listen.to_string()
    };
    let url = format!("http://{mapped}/v1/health");
    parse_http_url(&url)?;
    Ok(url)
}

pub fn parse_http_url(raw: &str) -> Result<HealthTarget, String> {
    if raw.is_empty()
        || raw
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err("invalid health URL".to_string());
    }
    let rest = raw
        .strip_prefix("http://")
        .ok_or_else(|| "health URL must start with http://".to_string())?;
    if rest.contains('#') {
        return Err("health URL must not contain a fragment".to_string());
    }

    let (authority, request_target) = match rest.find(['/', '?']) {
        Some(idx) => {
            let (auth, tail) = rest.split_at(idx);
            let target = if tail.starts_with('/') {
                tail.to_string()
            } else {
                format!("/v1/health{tail}")
            };
            (auth, target)
        }
        None => (rest, "/v1/health".to_string()),
    };

    if authority.is_empty() || authority.contains('@') {
        return Err("health URL has invalid host".to_string());
    }

    let (connect_host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let close = after_bracket
            .find(']')
            .ok_or_else(|| "health URL has unclosed IPv6 bracket".to_string())?;
        let host_inner = &after_bracket[..close];
        host_inner
            .parse::<Ipv6Addr>()
            .map_err(|_| "health URL has invalid IPv6 address".to_string())?;
        let port_part = &after_bracket[close + 1..];
        let port = if port_part.is_empty() {
            80
        } else {
            let port_str = port_part
                .strip_prefix(':')
                .ok_or_else(|| "health URL has invalid port".to_string())?;
            parse_port(port_str)?
        };
        (host_inner.to_string(), port)
    } else {
        match authority.split_once(':') {
            Some((host, port_str)) => {
                if host.is_empty() || port_str.contains(':') {
                    return Err("health URL has invalid host or port".to_string());
                }
                (host.to_string(), parse_port(port_str)?)
            }
            None => (authority.to_string(), 80),
        }
    };

    Ok(HealthTarget {
        connect_host,
        port,
        host_header: authority.to_string(),
        request_target,
    })
}

fn parse_port(s: &str) -> Result<u16, String> {
    if s.is_empty() {
        return Err("health URL has empty port".to_string());
    }
    let port: u16 = s
        .parse()
        .map_err(|_| format!("health URL has invalid port {s:?}"))?;
    if port == 0 {
        return Err("health URL port must be non-zero".to_string());
    }
    Ok(port)
}

pub async fn probe_once(url: &str, timeout_dur: Duration) -> Result<(), String> {
    let target = parse_http_url(url)?;
    probe_target(&target, timeout_dur).await
}

async fn probe_target(target: &HealthTarget, timeout_dur: Duration) -> Result<(), String> {
    tokio::time::timeout(timeout_dur, probe_inner(target))
        .await
        .map_err(|_| format!("health probe timed out after {}s", timeout_dur.as_secs()))?
}

async fn probe_inner(target: &HealthTarget) -> Result<(), String> {
    let mut stream = TcpStream::connect((target.connect_host.as_str(), target.port))
        .await
        .map_err(|e| {
            format!(
                "failed to connect to {}:{}: {e}",
                target.connect_host, target.port
            )
        })?;

    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nUser-Agent: collie-whistle-health\r\n\r\n",
        target.request_target, target.host_header
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("failed to send health request: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("failed to flush health request: {e}"))?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        let remaining = MAX_RESPONSE_BYTES + 1 - buf.len();
        let to_read = remaining.min(chunk.len());
        let n = stream
            .read(&mut chunk[..to_read])
            .await
            .map_err(|e| format!("failed to read health response: {e}"))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_RESPONSE_BYTES {
            return Err(format!(
                "health response exceeded {MAX_RESPONSE_BYTES} bytes"
            ));
        }
        if response_complete(&buf)? {
            break;
        }
    }

    parse_health_response(&buf)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyFraming {
    ContentLength(usize),
    Chunked,
    UntilEof,
}

fn parse_headers(head_bytes: &[u8]) -> Result<(u16, BodyFraming), String> {
    let head_str =
        std::str::from_utf8(head_bytes).map_err(|_| "HTTP response header is not valid UTF-8")?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "missing HTTP status line".to_string())?;
    let mut parts = status_line.split_ascii_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| "malformed HTTP status line".to_string())?;
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(format!("unexpected HTTP version {version:?}"));
    }
    let status_str = parts
        .next()
        .ok_or_else(|| "missing HTTP status code".to_string())?;
    let status: u16 = status_str
        .parse()
        .map_err(|_| format!("invalid HTTP status code {status_str:?}"))?;

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;

    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err("malformed HTTP header".to_string());
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if value
                .split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("chunked"))
            {
                is_chunked = true;
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            let parsed: usize = value
                .parse()
                .map_err(|_| format!("invalid Content-Length {value:?}"))?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err("conflicting Content-Length headers".to_string());
                }
            }
            content_length = Some(parsed);
        }
    }

    let framing = if is_chunked {
        BodyFraming::Chunked
    } else if let Some(len) = content_length {
        BodyFraming::ContentLength(len)
    } else {
        BodyFraming::UntilEof
    };
    Ok((status, framing))
}

fn response_complete(buf: &[u8]) -> Result<bool, String> {
    let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(false);
    };
    let body = &buf[pos + 4..];
    let (_status, framing) = parse_headers(&buf[..pos])?;
    Ok(match framing {
        BodyFraming::ContentLength(len) => body.len() >= len,
        BodyFraming::Chunked => decode_chunked(body).is_ok(),
        BodyFraming::UntilEof => false,
    })
}

pub fn parse_health_response(buf: &[u8]) -> Result<(), String> {
    let pos = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "incomplete HTTP response headers".to_string())?;
    let (status, framing) = parse_headers(&buf[..pos])?;
    if status != 200 {
        return Err(format!("health endpoint returned HTTP {status}"));
    }
    let raw_body = &buf[pos + 4..];
    let decoded_owned: Vec<u8>;
    let body: &[u8] = match framing {
        BodyFraming::Chunked => {
            decoded_owned = decode_chunked(raw_body)?;
            &decoded_owned
        }
        BodyFraming::ContentLength(len) => {
            if raw_body.len() < len {
                return Err("truncated HTTP response body".to_string());
            }
            &raw_body[..len]
        }
        BodyFraming::UntilEof => raw_body,
    };

    let json: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid health JSON: {e}"))?;
    if json.get("healthy").and_then(|v| v.as_bool()) == Some(true) {
        Ok(())
    } else {
        Err("health JSON missing \"healthy\": true".to_string())
    }
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(crlf) = data.windows(2).position(|w| w == b"\r\n") else {
            return Err("incomplete chunked response".to_string());
        };
        let size_line = std::str::from_utf8(&data[..crlf])
            .map_err(|_| "invalid UTF-8 in chunk size".to_string())?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| format!("invalid chunk size {size_hex:?}"))?;
        data = &data[crlf + 2..];
        if size == 0 {
            // Expect empty trailer (`\r\n`) or trailer lines ending in `\r\n\r\n`.
            if data == b"\r\n" || data.starts_with(b"\r\n") {
                return Ok(out);
            }
            if data.windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(out);
            }
            return Err("incomplete chunked trailer".to_string());
        }
        let Some(total) = size.checked_add(2) else {
            return Err("chunk size overflow".to_string());
        };
        if data.len() < total {
            return Err("truncated chunk data".to_string());
        }
        out.extend_from_slice(&data[..size]);
        if &data[size..total] != b"\r\n" {
            return Err("missing CRLF after chunk".to_string());
        }
        data = &data[total..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_maps_wildcards_to_loopback() {
        assert_eq!(
            listen_to_health_url("0.0.0.0:8080").unwrap(),
            "http://127.0.0.1:8080/v1/health"
        );
        assert_eq!(
            listen_to_health_url("[::]:9090").unwrap(),
            "http://[::1]:9090/v1/health"
        );
        assert_eq!(
            listen_to_health_url("127.0.0.1:7777").unwrap(),
            "http://127.0.0.1:7777/v1/health"
        );
        assert_eq!(
            listen_to_health_url("localhost:8080").unwrap(),
            "http://localhost:8080/v1/health"
        );
    }

    #[test]
    fn parse_http_url_validates_scheme_and_ipv6() {
        assert!(parse_http_url("https://127.0.0.1:8080/v1/health").is_err());
        assert!(parse_http_url("127.0.0.1:8080/v1/health").is_err());
        assert!(parse_http_url("http://user@127.0.0.1:8080/v1/health").is_err());
        assert!(parse_http_url("http://127.0.0.1:8080/v1/health#frag").is_err());

        let v6 = parse_http_url("http://[::1]:8081/v1/health").unwrap();
        assert_eq!(v6.connect_host, "::1");
        assert_eq!(v6.port, 8081);
        assert_eq!(v6.host_header, "[::1]:8081");
        assert_eq!(v6.request_target, "/v1/health");

        let no_path = parse_http_url("http://127.0.0.1:8080").unwrap();
        assert_eq!(no_path.request_target, "/v1/health");
    }

    #[test]
    fn parse_health_response_handles_content_length_and_chunked() {
        let normal = b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n{\"healthy\":true}";
        assert!(parse_health_response(normal).is_ok());

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10\r\n{\"healthy\":true}\r\n0\r\n\r\n";
        assert!(parse_health_response(chunked).is_ok());

        let unhealthy = b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\n\r\n{\"healthy\":false}";
        assert!(parse_health_response(unhealthy).is_err());

        let not_found = b"HTTP/1.1 404 Not Found\r\nContent-Length: 16\r\n\r\n{\"healthy\":true}";
        assert!(parse_health_response(not_found).is_err());

        let overflow = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n";
        assert!(parse_health_response(overflow).is_err());
    }
}
