//! Optional fixed-destination relay. The inner TLS stream is opaque to Whistle.
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
    routing::get,
    Router,
};
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{ffi::OsString, io, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{Notify, Semaphore},
    time::{sleep, timeout},
};

const FRAME: usize = 64 * 1024;
const WAIT: Duration = Duration::from_secs(60);

enum Consent {
    Standalone,
    Disabled,
    Managed { path: PathBuf, expected: String },
}

impl Consent {
    fn new(path: Option<OsString>, origin: Option<OsString>) -> Self {
        match (path, origin) {
            (None, None) => Self::Standalone,
            (Some(path), Some(origin)) if !path.is_empty() => {
                let Some(origin) = origin.to_str() else {
                    return Self::Disabled;
                };
                let Ok(uri) = origin.parse::<Uri>() else {
                    return Self::Disabled;
                };
                let Some(authority) = uri.authority() else {
                    return Self::Disabled;
                };
                if origin != format!("https://{authority}") || authority.as_str().contains('@') {
                    return Self::Disabled;
                }
                Self::Managed {
                    path: path.into(),
                    expected: format!("tunnel {origin}"),
                }
            }
            _ => Self::Disabled,
        }
    }

    async fn enabled(&self) -> bool {
        match self {
            Self::Standalone => true,
            Self::Disabled => false,
            Self::Managed { path, expected } => {
                let Ok(info) = tokio::fs::symlink_metadata(path).await else {
                    return false;
                };
                if !info.is_file() || info.len() != expected.len() as u64 {
                    return false;
                }
                tokio::fs::read(path)
                    .await
                    .is_ok_and(|bytes| bytes == expected.as_bytes())
            }
        }
    }
}

struct Tunnel {
    key: String,
    slots: Arc<Semaphore>,
}

pub fn route(key: String) -> io::Result<Router> {
    if key.len() != 64
        || !key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(io::Error::other("invalid WHISTLE_BACKUP_TUNNEL"));
    }
    let consent = Arc::new(Consent::new(
        std::env::var_os("WHISTLE_BACKUP_CONSENT"),
        std::env::var_os("WHISTLE_BACKUP_ORIGIN"),
    ));
    Ok(Router::new()
        .route("/.well-known/collie-barkup/v1", get(upgrade))
        .route_layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let consent = consent.clone();
                async move {
                    if !consent.enabled().await {
                        return Err(StatusCode::NOT_FOUND);
                    }
                    Ok(next.run(request).await)
                }
            },
        ))
        .with_state(Arc::new(Tunnel {
            key,
            slots: Arc::new(Semaphore::new(3)),
        })))
}

async fn upgrade(
    State(state): State<Arc<Tunnel>>,
    uri: Uri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    if uri.query().is_some() || headers.contains_key("origin") {
        return Err(StatusCode::FORBIDDEN);
    }
    let slot = state
        .slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    Ok(ws
        .max_message_size(FRAME)
        .max_frame_size(FRAME)
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            let _ = timeout(Duration::from_secs(900), relay(socket, &state.key)).await;
        }))
}

// Separate labels prevent reflecting a server response as client proof.
fn proof(key: &str, role: &[u8], server: &[u8], client: &[u8]) -> Hmac<Sha256> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts any key length");
    mac.update(role);
    mac.update(server);
    mac.update(client);
    mac
}

async fn authenticate(socket: &mut TcpStream, key: &str) -> io::Result<()> {
    let mut greeting = [0u8; 40];
    socket.read_exact(&mut greeting).await?;
    if &greeting[..8] != b"BARKUP01" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let nonce = rand::random::<[u8; 32]>();
    socket.write_all(&nonce).await?;
    let mut tag = [0u8; 32];
    socket.read_exact(&mut tag).await?;
    proof(key, b"barkup/v1", &greeting, &nonce)
        .verify_slice(&tag)
        .map_err(|_| io::ErrorKind::PermissionDenied)?;
    socket
        .write_all(
            &proof(key, b"whistle/v1", &greeting, &nonce)
                .finalize()
                .into_bytes(),
        )
        .await
}

// Pace each direction independently without buffering another queue of frames.
async fn pace(bytes: usize) {
    sleep(Duration::from_secs_f64(bytes as f64 / 1048576.0)).await;
}

// Only application bytes count as progress. Pings cannot keep a stalled
// session alive. A single direction can stay busy for the entire transfer.
async fn idle(activity: &Notify) -> io::Result<()> {
    loop {
        timeout(WAIT, activity.notified()).await?;
    }
}

async fn relay(socket: WebSocket, key: &str) -> io::Result<()> {
    let mut backend = timeout(Duration::from_secs(3), async {
        let mut stream = TcpStream::connect("127.0.0.1:18084").await?;
        authenticate(&mut stream, key).await?;
        Ok::<_, io::Error>(stream)
    })
    .await??;
    let (mut output, mut input) = socket.split();
    let (mut reader, mut writer) = backend.split();
    let activity = Notify::new();
    let upload = async {
        while let Some(Ok(frame)) = input.next().await {
            match frame {
                Message::Binary(data) => {
                    if !data.is_empty() {
                        activity.notify_one();
                    }
                    timeout(WAIT, writer.write_all(&data)).await??;
                    pace(data.len()).await;
                }
                Message::Ping(_) | Message::Pong(_) => {}
                _ => break,
            }
        }
        Ok::<(), io::Error>(())
    };
    let download = async {
        let mut buf = vec![0; FRAME / 2];
        loop {
            let count = reader.read(&mut buf).await?;
            if count == 0 {
                break;
            }
            activity.notify_one();
            timeout(
                WAIT,
                output.send(Message::Binary(buf[..count].to_vec().into())),
            )
            .await?
            .map_err(io::Error::other)?;
            pace(count).await;
        }
        Ok::<(), io::Error>(())
    };
    tokio::select! {
        r = upload => r,
        r = download => r,
        r = idle(&activity) => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn consent_tracks_mode_without_restarting() {
        let path = std::env::temp_dir().join(format!("whistle-mode-{}", rand::random::<u64>()));
        let origin = OsString::from("https://backup.example:1234");
        let file = path.clone().into_os_string();
        assert!(Consent::new(None, None).enabled().await);
        assert!(!Consent::new(None, Some(origin.clone())).enabled().await);
        assert!(!Consent::new(Some(file.clone()), None).enabled().await);
        let mode = Consent::new(Some(file), Some(origin));
        assert!(!mode.enabled().await);
        for (contents, allowed) in [
            ("local", false),
            ("tunnel https://backup.example:1234", true),
            ("tunnel https://backup.example:1234\n", false),
            ("tunnel https://backup.example:1235", false),
            ("private", false),
        ] {
            std::fs::write(&path, contents).unwrap();
            assert_eq!(mode.enabled().await, allowed);
        }
        std::fs::remove_file(path).unwrap();
        assert!(!mode.enabled().await);
    }

    #[tokio::test(start_paused = true)]
    async fn one_way_traffic_resets_the_session_idle_timer() {
        let progress = Notify::new();
        let activity = async {
            for _ in 0..4 {
                sleep(WAIT / 2).await;
                progress.notify_one();
            }
        };
        let started = tokio::time::Instant::now();
        let (error, ()) = tokio::join!(idle(&progress), activity);
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= WAIT * 3);
    }

    #[test]
    fn only_explicit_lower_hex_keys_enable_the_route() {
        for key in [
            "".into(),
            "a".repeat(63),
            "A".repeat(64),
            "g".repeat(64),
            "f".repeat(65),
        ] {
            assert!(route(key).is_err());
        }
        assert!(route("ab01".repeat(16)).is_ok());
    }
    #[tokio::test]
    async fn unrelated_local_service_receives_no_payload() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        peer.write_all(&[1; 40]).await.unwrap();
        assert!(authenticate(&mut client, &"f".repeat(64)).await.is_err());
        drop(client);
        assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
    }
}
