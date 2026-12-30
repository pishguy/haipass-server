# HaioPass Server

> **⚠️ Under development:** This project is still under active development.
> Before using it on a server, carefully read the requirements, security notes,
> and limitations in this README.

GUI-less Linux server build of [HaioBypass](https://github.com/haioco/haiopass).
It logs in to a HaioGate account, connects to the tunnel, and exposes local
HTTP + SOCKS5 proxies that route only the allowlisted domains through the
tunnel; everything else goes direct.

No GUI, Tauri, WebView, GTK, X11, keyring or TUN dependency.

```
client ──HTTP/SOCKS5──► haipass-server ──allowlisted──► HaioGate tunnel
                                   └────everything else──► direct
```

## Features

- **Account login** with mobile number + OTP, account picker, and automatic
  handling of both password accounts and device-locked accounts (server-side
  CSR enrollment).
- **Device identity persistence** in a `0600` key file so device-locked
  accounts reconnect automatically after reboot.
- **Direct bypass list** (`bypass` command, `--bypass`, `--bypass-file`) for
  domains that must always go direct even if they appear in the allowlist.
- **systemd unit** with `Restart=always` and `WantedBy=multi-user.target` so
  the proxy starts on server boot.
- **Same tunnel/proxy/domain code as the desktop app** (HTTP proxy, SOCKS5
  TCP+UDP, allowlist + hourly refresh, failover dialing).
- Also accepts a manual `haio://` link via `set-key` for guest/provisioned keys.

## Build

```bash
cargo build --release
install -m 755 target/release/haipass-server /usr/local/bin/haipass-server
```

The binary has no desktop libraries (no GTK/WebKit/keyring).

## Usage on a Linux server

```bash
git clone https://github.com/pishguy/haipass-server.git
cd haipass-server
cargo build --release

sudo bash deploy/install.sh

sudo haipass-server --config /var/lib/haipass-server login
sudo systemctl restart haipass-server
systemctl status haipass-server
```

Managing direct bypass domains:

```bash
sudo haipass-server --config /var/lib/haipass-server bypass add example.com,internal.local
```

The systemd service is enabled on boot, so after the initial login the server
reconnects automatically after a reboot. See the sections below for OTP login
options, bypass management and service details.

## Quick start (interactive)

```bash
# 1. Log in (mobile -> OTP -> choose account)
haipass-server login

# 2. Optional: domains that must always go DIRECT
haipass-server bypass add example.com,internal.example

# 3. Run in foreground or as a daemon
haipass-server run --bind 127.0.0.1
# or background:
haipass-server start

# 4. Check / stop
haipass-server status
haipass-server stop
```

Clients use the local endpoints:

```bash
curl -x http://127.0.0.1:11032 https://example.com
curl --socks5-hostname 127.0.0.1:11031 https://example.com
```

Default ports are HTTP **11032** and SOCKS5 **11031**. Keep the default
loopback bind unless you protect the ports with a firewall/VPN: the listeners
have no authentication of their own.

## Login without prompts (provisioning)

```bash
haipass-server login --mobile 09123456789 --otp 123456 --account <account-id>
```

Other options: `--device-name <name>`, `--portal-url <https://.../>`.
`logout` removes the saved portal session, device key and HaioGate tunnel
config.

For a manually issued link instead of account login:

```bash
haipass-server set-key 'haio://PASSWORD@gate.example.com:443?sni=example.com'
```

## Direct bypass domains

Bypass rules always win over the tunnel allowlist (for the matched domain and
its subdomains):

```bash
haipass-server bypass list
haipass-server bypass set google.com,github.com
haipass-server bypass add internal.example
haipass-server bypass remove internal.example

# Or pass at startup / from systemd env:
haipass-server run --bypass example.com,another.example
haipass-server run --bypass-file /etc/haipass-server/bypass.txt
```

The `bypass` subcommands persist into `state.json`; restart the daemon/service
after changing them. `--bypass-file` has one domain per line, `#` comments
allowed.

## systemd (starts automatically after server reboot)

```bash
sudo bash deploy/install.sh

# one-time login into the service state directory
sudo haipass-server --config /var/lib/haipass-server login

# start + enable on boot is done by install.sh; start/restart now:
sudo systemctl restart haipass-server
systemctl status haipass-server
journalctl -u haipass-server -f
```

`deploy/haipass-server.service` runs:

```
/usr/local/bin/haipass-server run
```

with `EnvironmentFile=-/etc/haipass-server/env` and
`HAIPASS_CONFIG_DIR=/var/lib/haipass-server`, so the login/device key/state
survive a reboot. See `deploy/env.example` for ports, bind and bypass env vars.

If you prefer the daemon commands yourself:

```bash
HAIPASS_CONFIG_DIR=/var/lib/haipass-server haipass-server start
HAIPASS_CONFIG_DIR=/var/lib/haipass-server haipass-server status
```

## State files

Stored in `--config <dir>` (or `HAIPASS_CONFIG_DIR`, default
`~/.haipass-server`), created owner-only:

| File | Contents |
|---|---|
| `state.json` | Gate config, cached domains, bypass list, device certificate metadata (no private key) |
| `portal-session.json` | Portal access/refresh tokens (mode 0600) |
| `device-<identity>.key` | Device-locked account private key (mode 0600) |
| `haipass-server.pid` | Daemon PID file |
| `haipass-server.log` | Background `start` log |

## Notes / limits

- Proxy listeners only (HTTP/SOCKS5); there is no TUN device in this server build.
- Domain allowlist is fetched from the same endpoint as the desktop app and
  refreshed hourly; the built-in fallback list is used when offline.
- Only one account/link is active at a time; run another config dir for a
  second instance.
- Binding to `0.0.0.0` exposes an unauthenticated proxy — restrict it with a
  firewall or private interface.
