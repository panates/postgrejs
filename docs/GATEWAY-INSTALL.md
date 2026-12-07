# Installing postgrejs-gateway and postgrejs-agent

The gateway is versioned apart from the npm packages, from 1.0.0 on, and each of its releases
is a GitHub Release of its own, tagged `gateway-v1.0.0` and so on. It attaches the binaries of
[the proxy](GATEWAY.md) and [the agent](GATEWAY-AGENT.md) for each platform: Linux (static, x86_64
and arm64), macOS (Apple silicon) and Windows (x86_64), with a `SHA256SUMS`, and pushes container
images of both. To build one yourself, run `cargo build --release` in `gateway/`.

The same release attaches the validator module for token logins and the agent's PostgreSQL
extension; [GATEWAY-AGENT.md](GATEWAY-AGENT.md) says how to install each.

## install.sh and systemd

`gateway/install.sh` downloads the binaries of a release for Linux (x86_64 and arm64) or macOS on
Apple silicon, checks each archive against the release's `SHA256SUMS`, and installs them to
`/usr/local/bin`. On Linux, `--systemd` also installs the services:

```bash
curl -fsSL https://www.postgrejs.com/gateway/install.sh | sudo sh -s -- --systemd
```

- `--version 1.0.0` installs that release instead of the latest. `gateway-v1.0.0` works too.
- `--binary gateway` or `--binary agent` installs one of the two. The default is both.
- `--prefix /opt/postgrejs` installs to `/opt/postgrejs/bin`, and the services run them from
  there.

`--systemd` creates the system user `postgrejs` and `/etc/postgrejs`, owned by root and readable
by the group, and installs `postgrejs-gateway.service` and `postgrejs-agent.service` to
`/etc/systemd/system`. It starts nothing. The services run as `postgrejs`, read
`/etc/postgrejs/gateway.toml` and `/etc/postgrejs/agent.toml`, and restart after a failure.
`systemctl reload` sends `SIGHUP`, which reads the file again (see
[The configuration file](GATEWAY.md#the-configuration-file)). Write the file, then start the service:

```bash
sudo chown postgrejs: /etc/postgrejs/gateway.toml
```

```bash
sudo chmod 600 /etc/postgrejs/gateway.toml
```

```bash
sudo systemctl enable --now postgrejs-gateway
```

A file that holds a password must belong to `postgrejs` and be mode `0600`: the binaries refuse
one that others can read. The agent's registration key goes in a `key_file` with the same owner
and mode, not in `PGAGENT_KEY`. A reload reads the key file again, but a service's environment
stays as it was at start. The agent's service has `/run/postgrejs-agent` for the validator socket
of [token logins](GATEWAY-AGENT.md#token-logins-on-postgresql-18): set `socket =
"/run/postgrejs-agent/validator.sock"` under `[validator]`.

Both services run with a read-only filesystem and no capabilities, except that the proxy may bind
a port below 1024. The proxy's open-file limit is 65536, two for each connection. Windows has
[install.ps1](#installps1-and-windows-services); Intel Macs have no binary, so build one there.

## install.ps1 and Windows services

`gateway/install.ps1` does the same on Windows. It downloads the `.zip` archives of a release for
x86_64, which Windows on Arm runs emulated, checks each against `SHA256SUMS`, and installs them to
`C:\Program Files\postgrejs`. `-Service` registers the services as well, so run it in a PowerShell
started as an administrator:

```powershell
& ([scriptblock]::Create((Invoke-RestMethod https://raw.githubusercontent.com/panates/postgrejs/main/gateway/install.ps1))) -Service
```

`-Version 1.0.0`, `-Binary gateway` or `-Binary agent`, and `-Prefix D:\postgrejs` work as
install.sh's flags do.

`-Service` registers `postgrejs-gateway` and `postgrejs-agent` with the Service Control Manager.
Each runs as a virtual account of its own, `NT SERVICE\postgrejs-gateway` and
`NT SERVICE\postgrejs-agent`, starts after boot (delayed), and is restarted 2 seconds after it
fails. It reads `%ProgramData%\postgrejs\gateway.toml` or `agent.toml`, and writes its log to
`%ProgramData%\postgrejs\logs\postgrejs-gateway.log` or `postgrejs-agent.log`, a line for each
event with the time in UTC and the level in front. Past 10 MiB the file is renamed to
`postgrejs-gateway.1.log` and a new one started; four old files are kept. The script starts
nothing. Write the file, then start the service:

```powershell
notepad C:\ProgramData\postgrejs\gateway.toml
Start-Service postgrejs-gateway
```

`sc.exe control postgrejs-gateway paramchange` reads the file and the certificates again, as
`SIGHUP` does on Linux.

`%ProgramData%\postgrejs` is open to SYSTEM and the Administrators, and the two service accounts
may read it; they may write only in `logs`. The binaries do not check a file's permissions on
Windows as they do on Linux, so this directory is what keeps a password in a configuration file
private: keep such files, the agent's `key_file` and the TLS keys in it, where the services can
also read them. A service that cannot start, because its file has an error for instance, stops
with the service-specific error 1, which the System event log records, and its own log says what
was wrong.

Running the script again installs another release over the first and keeps the services and
their files. A running service keeps the old binary until it restarts:
`Restart-Service postgrejs-gateway`.

Windows Firewall keeps other machines off the proxy's port until a rule lets them in; the agent
only connects out and needs none. For a proxy on port 443:

```powershell
New-NetFirewallRule -DisplayName postgrejs-gateway -Direction Inbound -Action Allow -Protocol TCP -LocalPort 443 -Program "C:\Program Files\postgrejs\postgrejs-gateway.exe"
```

The binaries take `--service` from the Service Control Manager only; given at a prompt, it stops
with an error.

## Container images

Each gateway release pushes `panates/postgrejs-gateway` and `panates/postgrejs-agent` to Docker Hub
for `linux/amd64` and `linux/arm64`, tagged with the version (`1.0.0`, without `gateway-v`) and
`latest`. Each holds the static binary attached to the same release, on
`gcr.io/distroless/static-debian12:nonroot`: no shell, uid 65532, and the CA bundle the agent checks
a proxy's certificate against. The image's entry point is the binary, so arguments after the image
name are its flags.

```bash
docker run -p 8080:8080 -p 127.0.0.1:9090:9090 panates/postgrejs-gateway:1.0.0 \
  --upstream db.internal:5432 --allow-origin https://app.example.com
```

The image sets `PGGATEWAY_LISTEN=0.0.0.0:8080` and `PGGATEWAY_METRICS_LISTEN=0.0.0.0:9090`
(the agent's, `PGAGENT_METRICS_LISTEN=0.0.0.0:9091`), because an address of `127.0.0.1` inside a
container cannot be reached from outside it. A variable wins over the configuration file, so
`[listen] address` and `[metrics] listen` in a file have no effect until you override the
variable with `-e` or `env`. Keep the metrics port off the internet: publish it to `127.0.0.1`,
as above, or leave it to the cluster's network.

There is no `HEALTHCHECK`, because the image has no `curl` to run one with. In Kubernetes, point
the probes at the metrics port:

```yaml
livenessProbe:
  httpGet: { path: /healthz, port: 9090 }
readinessProbe:
  httpGet: { path: /readyz, port: 9090 }
```

Put a connection string with a password in a Secret and name the mounted file with `url_file` or
`monitor_url_file`, or pass it as `PGGATEWAY_STATE_URL` from the Secret. The proxy reads such a
file whatever its mode. A configuration file that holds a password itself must not be readable
by the group or by everyone, which a Secret mounted with the default mode `0644` is; keep the
configuration file in a ConfigMap and the passwords out of it.
