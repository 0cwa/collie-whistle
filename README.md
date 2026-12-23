# Collie Whistle

A small self-hosted UnifiedPush server, compatible with ntfy clients. Part of the
Collie suite. It runs standalone; [Collie Pack](https://github.com/0cwa/collie-pack)
also runs it as an independent sidecar. Whistle does not depend on Pack.

See [the spec](docs/SPEC.md).

## Run it

```
cargo build --release --locked
target/release/collie-whistle
```

It listens on `127.0.0.1:8080` by default, which suits a reverse proxy or tunnel on the same
machine. Set `WHISTLE_LISTEN=0.0.0.0:8080` only to serve a LAN. Point a UnifiedPush
distributor (ntfy Android, KUnifiedPush) at the server's base URL, and put a TLS reverse
proxy in front for anything beyond a local network. The same server is a library:
`collie_whistle::serve(listener, Config::default())` runs it inside another process.

Configuration is by environment variable:

| Variable | Default | Meaning |
| --- | --- | --- |
| `WHISTLE_LISTEN` | `127.0.0.1:8080` | address to listen on |
| `WHISTLE_LISTEN_FD` | unset | Unix only: inherited listening TCP socket file descriptor; overrides `WHISTLE_LISTEN` |
| `WHISTLE_CACHE_SECONDS` | `3600` (1 h) | how long a message stays available for `since=` |
| `WHISTLE_MAX_MESSAGES` | `10000` | messages kept in total, oldest dropped first |
| `WHISTLE_MAX_PER_TOPIC` | `100` | messages kept per topic; a busy topic loses only its own oldest |
| `WHISTLE_PUBLISH_RATE` | `100` | publishes per second over all topics (429 beyond that), `0` for no limit |
| `WHISTLE_TOPIC_PUBLISH_RATE` | `5` | publishes per second to one topic, `0` for no limit |
| `WHISTLE_SUBSCRIBE_RATE` | `100` | subscribe requests (including `poll=1`) per second, `0` for no limit |
| `WHISTLE_MAX_LIVE_TOPICS` | `4096` | topics with a live subscriber at once; more get 429 |
| `WHISTLE_MAX_SUBSCRIBERS_PER_TOPIC` | `16` | live subscribers of one topic; more get 429 |
| `WHISTLE_MAX_CONNECTIONS` | `512` | open connections at once; more wait to be accepted. Three quarters may be live subscriptions, so publishers and `/v1/health` keep room |
| `WHISTLE_KEEPALIVE_SECONDS` | `45` | keepalive event / WebSocket ping interval |
| `WHISTLE_BACKUP_TUNNEL` | unset | private local handoff key for the [optional backup route](#optional-backup-route) |
| `WHISTLE_BACKUP_CONSENT` | unset | supervisor-managed mode file, used together with the origin |
| `WHISTLE_BACKUP_ORIGIN` | unset | canonical public HTTPS origin without a trailing slash |
| `WHISTLE_TOKEN` | unset | token that subscribers must present (see below); unset, anyone may subscribe |

A client gets 10 s to send its request header and a publisher 10 s to send its body, and a
connection that accepts no data for 60 s is closed. A
WebSocket that sends no frame (pongs count) for two keepalive intervals is dropped.

The cache lives in memory: a restart forgets undelivered messages, and clients that reconnect
with an unknown `since=` id get everything still cached (nothing, after a restart). Message
bodies longer than 4096 bytes are cut to their first 4096 bytes. For UnifiedPush publishes
(`?up=1`), invalid UTF-8—including a character cut by truncation—is stored as base64.

Without `WHISTLE_TOKEN`, anyone who knows a topic name can publish to it and read it, so
topics should stay high-entropy, as the distributors generate them. With it, subscribing
(`/json`, `/sse`, `/ws`, also with `poll=1`) needs the token, so nobody else can read your
topics or use the server as their own push service. Publishing, discovery and `/v1/health`
stay open: a UnifiedPush application server only gets the endpoint URL from the distributor
and has no way to add a token, which is also why ntfy's docs give anonymous write access to
`up*` topics on a private server. Anyone who knows a topic can still publish to it, so topics
must still be high-entropy.

Subscribers send the token the way ntfy clients do. KUnifiedPush: set the ntfy provider's
authentication to Bearer with the token as secret. ntfy Android: add a user for the server
with any user name and the token as password, or a custom header
`Authorization: Bearer <token>`. Clients that can only change the URL can add
`?auth=<base64url of "Bearer <token>">`, as ntfy accepts. A request without credentials gets
403, one with a wrong token 401, as ntfy answers. Prefer the header where the client allows
it: a reverse proxy may log the URL. Whistle compares the token in constant time and never
logs it, but does not limit wrong guesses, so use a long random one (`openssl rand -hex 32`);
it must be printable ASCII without spaces.

The limits above are mitigation, not protection. Whistle has no client identity, so every
limit is global or per topic: a determined client can still use up a limit and make others
wait or get 429. For a server reachable from the internet, also limit per client address in
the reverse proxy or tunnel in front of it.

## Development checks

CI checks formatting, lint, the release build, unit and socket tests, and protocol
conformance against the built binary (see [docs/CONFORMANCE.md](docs/CONFORMANCE.md)):

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
cargo test --locked
```

Start the server separately and run the conformance suite:

```
WHISTLE_LISTEN=127.0.0.1:8080 target/release/collie-whistle &
conformance/run.sh http://127.0.0.1:8080
```

[`tools/android-proof/`](tools/android-proof/) contains `proof.sh jsonhttp|ws` to check
that a 4096-byte binary payload reaches a test connector through the stock ntfy Android
debug app, including after reconnect. It requires an emulator, a receiver APK,
`DEVICE_URL` and `PUBLISH_URL`; see the script for its environment variables.

## Containers

Prebuilt `0cwa` GHCR images are not published yet. Build locally using the
`Containerfile`; CI builds and smoke-tests local Linux amd64 and arm64 images
without publishing them. The image runs as a non-root user. It listens on
`0.0.0.0:8080` inside the container by default and accepts the same environment
variables as the standalone binary.

Generate a subscription token and keep it for configuring your distributors.

```sh
export WHISTLE_TOKEN=$(openssl rand -hex 32)
```

With Docker, build and run from the repository root.

```sh
docker build -f Containerfile -t collie-whistle .
docker run --rm -e WHISTLE_TOKEN -p 127.0.0.1:8080:8080 collie-whistle
```

With rootless Podman, run these commands as your usual user.

```sh
podman build -f Containerfile -t localhost/collie-whistle .
podman run --rm -e WHISTLE_TOKEN -p 127.0.0.1:8080:8080 localhost/collie-whistle
```

Point a TLS reverse proxy on the host at `http://127.0.0.1:8080`. If you run
both services in Compose, leave Whistle's port unpublished and point the TLS
reverse proxy at `http://whistle:8080` over their shared network, using `whistle`
as the service name.

CI does not verify live internet TLS proxies, phone or distributor acceptance, or
end-to-end deployment of the optional experimental backup WebSocket relay. These
paths depend on the deployment and should be tested there.

## Optional backup route

Leave `WHISTLE_BACKUP_TUNNEL` unset for a push-only server. When explicitly
enabled, the binary accepts WebSocket upgrades at
`/.well-known/collie-barkup/v1`. The client sends binary messages of up to
64 KiB without query parameters or an Origin header. Use a public HTTPS
proxy supporting WebSockets. The route has no subscriber login. The backup
server authenticates the phone inside an independent pinned TLS session.

Whistle forwards only to `127.0.0.1:18084` after mutual authentication.
The local services share 32 random bytes encoded as 64 lowercase hex
characters, supplied privately by the supervisor. Keep this value separate
from the push token and never include it in the QR code. Whistle limits
backups to three concurrent connections, 1 MiB/s each way per connection,
60 seconds without payload in either direction, 60 seconds per write and
15 minutes per session. The client should
resume interrupted transfers.

For managed hosting set both consent variables. Whistle checks the mode
file before every upgrade. Its entire content must equal `tunnel ` followed
by the configured origin, with no trailing newline. If either variable is
missing, the file is unreadable or the content differs, requests return 404.
Omit both variables for standalone operation. When disabling backups, stop
the local listener to close active backup streams. Whistle can remain running
and retain its push cache.

## Collie projects

- [collieim-android](https://github.com/0cwa/collieim-android) ([collie.im](https://collie.im), [F-Droid](https://repo.collie.im/))
- [Collie-Desktop](https://github.com/0cwa/Collie-Desktop)
- [collie-pack](https://github.com/0cwa/collie-pack)
- [colliesocket](https://github.com/0cwa/colliesocket)
- [collie-barkup](https://github.com/0cwa/collie-barkup)
- [collie-howl](https://github.com/0cwa/collie-howl)
- [Collieglot](https://github.com/0cwa/Collieglot)
- [SpeechDog](https://github.com/0cwa/SpeechDog)
- [collie-release-engineering](https://github.com/0cwa/collie-release-engineering)

## Community and contributing

Join the [Matrix room](https://matrix.to/#/#collieim:worldethicaldataforum.org),
ask in [Discussions](https://github.com/0cwa/collieim-android/discussions), or
submit [issues and pull requests](https://github.com/0cwa/collie-whistle/issues).
Report security issues through [private advisories](https://github.com/0cwa/collie-whistle/security/advisories/new).

Whistle is an HTTP push server with no UI translations or Weblate project. Help
translate Collie IM Android on Hosted Weblate:

[![Translation status](https://hosted.weblate.org/widget/collie-im/svg-badge.svg)](https://hosted.weblate.org/engage/collie-im/?utm_source=widget)

Support Collie via [Liberapay](https://liberapay.com/Collie/) or
[GitHub Sponsors](https://github.com/sponsors/0cwa).
