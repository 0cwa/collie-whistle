# Installing Collie Whistle on Linux

Choose one service per host port. For Docker Compose or rootless Podman,
see [container deployment](deploy/README.md). For a standalone service,
install the binary first, then choose a systemd user or system service.

## Build from source

From the repository root with Rust and Cargo installed:

```sh
cargo build --release --locked &&
sudo install -m 0755 target/release/collie-whistle /usr/local/bin/collie-whistle
```

## Alternatively, use a release archive

When a [GitHub release](https://github.com/0cwa/collie-whistle/releases)
provides Linux archives, download the archive for your CPU and `SHA256SUMS`
from that same trusted release into an empty directory. Use `amd64` for
x86-64 or `arm64` for AArch64. Set the tag and architecture below to match.
The checksum detects corruption, so check the source of the checksum too.

```sh
tag=v0.1.0
arch=amd64
bundle="collie-whistle-$tag-linux-$arch"
awk -v file="$bundle.tar.gz" '$2 == file { print }' SHA256SUMS |
    sha256sum --check --strict - &&
tar -xzf "$bundle.tar.gz" &&
cd "$bundle" &&
sudo install -m 0755 collie-whistle /usr/local/bin/collie-whistle
```

Stay in the extracted directory for the system service instructions.

## User service

Run as the user who will serve requests. Install the executable in its
final location first, as the generated unit records its path.

```sh
/usr/local/bin/collie-whistle init --systemd-user --enable
systemctl --user status collie-whistle.service
```

This creates `token` and `env` in `${XDG_CONFIG_HOME:-$HOME/.config}/collie-whistle`,
writes a user unit, starts it and checks health. Existing files are kept.
To prepare files only, run `collie-whistle init`. For another port, pass
`--listen 127.0.0.1:8081` on first setup. Edit `env` and restart the service
for later changes. To keep the service running after logout, use
`loginctl enable-linger "$USER"` where permitted.

## System service

The supplied unit requires systemd 251 or newer for the `%d` credential
directory. The first command checks the running system manager. If the
check fails, use the user service above. On a fresh host, run from the
repository root or the extracted archive directory:

```sh
systemctl show --property=Version --value | awk 'END { exit !($1 + 0 >= 251) }' &&
sudo useradd --system --user-group --no-create-home --shell /usr/sbin/nologin collie-whistle &&
sudo /usr/local/bin/collie-whistle init --config-dir /etc/collie-whistle &&
sudo install -m 0644 collie-whistle.service /etc/systemd/system/collie-whistle.service &&
sudo systemctl daemon-reload &&
sudo systemctl enable --now collie-whistle.service &&
systemctl status collie-whistle.service
```

The unit loads `/etc/collie-whistle/token` as a systemd credential and
reads settings from `/etc/collie-whistle/env`. Leave both token variables
out of that file. The unit sets `WHISTLE_TOKEN_FILE` for you.

## Check the server

```sh
collie-whistle health --url http://127.0.0.1:8080/v1/health &&
test "$(curl -sS -o /dev/null -w '%{http_code}' 'http://127.0.0.1:8080/upcheck/json?poll=1')" = 403
```

Adjust the port if necessary. Both checks must pass before exposing the
server. An anonymous subscription must return HTTP 403.
Configure your distributor with the contents
of the private token file as described in the [README](README.md#run-it).
The binary alone does not read the generated files automatically. Outside
systemd, pass `WHISTLE_TOKEN_FILE` and any other settings explicitly.
For public access, set up a [TLS reverse proxy](deploy/README.md#reverse-proxy).
Restarting Whistle clears its in-memory message cache.
