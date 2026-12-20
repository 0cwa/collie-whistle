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
use std::{io, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Semaphore,
    time::{sleep, timeout},
};

const FRAME: usize = 64 * 1024;
const WAIT: Duration = Duration::from_secs(60);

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
    Ok(Router::new()
        .route("/.well-known/collie-barkup/v1", get(upgrade))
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

async fn relay(socket: WebSocket, key: &str) -> io::Result<()> {
    let mut backend = timeout(Duration::from_secs(3), async {
        let mut stream = TcpStream::connect("127.0.0.1:18084").await?;
        authenticate(&mut stream, key).await?;
        Ok::<_, io::Error>(stream)
    })
    .await??;
    let (mut output, mut input) = socket.split();
    let (mut reader, mut writer) = backend.split();
    let upload = async {
        while let Some(Ok(frame)) = timeout(WAIT, input.next()).await? {
            match frame {
                Message::Binary(data) => {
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
            let count = timeout(WAIT, reader.read(&mut buf)).await??;
            if count == 0 {
                break;
            }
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
    tokio::select! {r=upload=>r,r=download=>r}
}

#[cfg(test)]
mod tests {
    use super::*;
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
