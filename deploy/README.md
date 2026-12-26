# Running Whistle in a container

Choose one example and run the commands from the repository root on Linux.
Both publish only `127.0.0.1:8080` on the host. Inside the container,
Whistle listens on all interfaces for port forwarding. Keep the container
network private. The server runs as UID and GID 65532 with a read-only
root filesystem, no Linux capabilities and no privilege escalation.

Whistle keeps messages in memory and needs no data volume. Restarting it
clears the cache. Both examples limit the service to one CPU and 256 MiB.
Adjust the limits for your traffic.

## Subscription token

Create a dedicated file outside the repository once. Keep the directory
private. If you already have a token here, skip generation and reuse it.

```sh
export WHISTLE_TOKEN_PATH="$HOME/.config/whistle-container/token"
(umask 077 && mkdir -p "$(dirname "$WHISTLE_TOKEN_PATH")" &&
    set -C && openssl rand -hex 32 > "$WHISTLE_TOKEN_PATH")
```

Transfer the token privately to your [distributor](../README.md#run-it).
It protects subscriptions. Publication and health checks remain open.
The examples leave the optional backup route disabled.

## Docker Compose

Use Docker Engine 28.3.3 or newer with the Compose plugin and default bridge
networking. [Before 28.0.0](https://docs.docker.com/engine/network/port-publishing/),
LAN peers could reach ports published on loopback. On 28.2.x through 28.3.2,
[a firewalld reload could expose them again](https://docs.docker.com/engine/release-notes/28/#2833).

These commands assume a local rootful daemon without user namespace
remapping and a filesystem supporting POSIX access control lists.
Install `setfacl` from your distribution's ACL tools if needed.

```sh
export WHISTLE_IMAGE=localhost/collie-whistle:local
docker build -f Containerfile -t "$WHISTLE_IMAGE" .
setfacl -m u:65532:r-- "$WHISTLE_TOKEN_PATH"
docker compose -f deploy/compose.yml config
docker compose -f deploy/compose.yml up -d
docker compose -f deploy/compose.yml ps
docker compose -f deploy/compose.yml exec whistle /collie-whistle health
```

The bind mount is read-only and uses a private SELinux label (`:Z`).
Only grant read access to the mapped container UID. With rootless Podman
and the Docker Compose plugin, start the API socket first with
`systemctl --user start podman.socket`. Replace `docker` with `podman` and use
`podman unshare setfacl -m u:65532:r-- "$WHISTLE_TOKEN_PATH"` instead.
After replacing the token, repeat the ACL step and recreate the container
with `up -d --force-recreate` so it sees the new file.

## Rootless Podman Quadlet

Use [Podman 4.7.2 or newer](https://docs.podman.io/en/v4.7.2/markdown/podman-systemd.unit.5.html)
with systemd user services and cgroup v2. The unit shares its service name
with the [standalone user service](../INSTALL.md#user-service). Install only
one of them.

The Quadlet generator uses the user manager's configuration directory.
If only your shell sets `XDG_CONFIG_HOME`, the generator still uses
`$HOME/.config`. Run `systemd-path` as a transient user service to pick up
the manager's settings, then check the generated service's source file
before starting it. Run as your usual user:

```sh
podman build -f Containerfile -t localhost/collie-whistle:local .
podman secret create whistle-token "$WHISTLE_TOKEN_PATH"
config=$(systemd-run --user --pipe --wait --quiet --collect systemd-path user-configuration) &&
quadlets="$config/containers/systemd" &&
mkdir -p "$quadlets" &&
install -m 0644 deploy/quadlet/collie-whistle.container "$quadlets/" &&
systemctl --user daemon-reload &&
source_file=$(systemctl --user show --property=SourcePath --value collie-whistle.service) &&
test "$source_file" -ef "$quadlets/collie-whistle.container" &&
systemctl --user start collie-whistle.service &&
systemctl --user status collie-whistle.service &&
podman healthcheck run systemd-collie-whistle
```

Podman copies the secret and mounts it for UID 65532 with mode 0400.
To rotate it, stop the service, replace the Podman secret from the new
file and start the service again. The unit starts with the user manager.
Use `loginctl enable-linger "$USER"` to keep it running after logout.

## Release images

When a release offers a public image, skip the local build and use
`ghcr.io/0cwa/collie-whistle:<tag>` with the actual release tag as
`WHISTLE_IMAGE` or the Quadlet `Image=` value. For Quadlet, edit the
installed file before reloading systemd. Maintainers should check package
visibility on first publication and verify an anonymous pull from a clean
client before advertising the image.

## Reverse proxy

Point a TLS proxy on the host at `http://127.0.0.1:8080`. Adapt the
[Caddy](reverse-proxy/Caddyfile.example) or
[nginx](reverse-proxy/nginx.conf.example) example to your domain and
certificates. Forward the entire path, query and Authorization header.
Keep buffering off for JSON and SSE streams, allow WebSocket upgrades,
and set idle timeouts above the keepalive interval (45 seconds by default).

Use a current Caddy release ([at least 2.5.0](https://github.com/caddyserver/caddy/releases/tag/v2.5.0))
and leave [`log_credentials`](https://caddyserver.com/docs/caddyfile/options#log-credentials)
disabled. Older versions can record `Authorization` headers even in error logs.

Prefer the `Authorization` header. Access and error logs at any proxy may
record topic names and `?auth=` credentials. Disabling access logs still
leaves error logs to check. Limit requests per client address at the public edge.

Check `curl -fsS http://127.0.0.1:8080/v1/health` locally and then check
`/v1/health` over public HTTPS. Test a live subscription through the proxy
with your distributor before relying on delivery.
