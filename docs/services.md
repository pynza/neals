# `neals.services`

Declare preferred ports for binds **inside** the project network namespace.
On the host, `nealsd` gives each TCP service a dedicated `127.53.x.y` address
and proxies the preferred port into the guest (so two projects can both expose
`:3306` without colliding).

| Declaration | Meaning |
|-------------|---------|
| `services.redis.port = 6379` | Guest binds `:6379`; host `127.53.x.y:6379`; not proxied |
| `services.api = { port = 8000; proxy = true; }` | Same + reverse proxy `api.<project>.localhost` |
| `services.backend.socket = "backend.sock"` | UNIX socket under `NEALS_RUNTIME`, proxied |

Legacy `neals.route.<name> = "tcp" | "*.sock"` still works (ephemeral TCP +
proxy, or UNIX) but is deprecated — prefer `neals.services`.

## Hostnames (hybrid DNS)

| Where | Name | Resolves to |
|-------|------|-------------|
| Inside the project netns | `{service}` (e.g. `db`, `mailpit`) | `127.0.0.1` |
| Inside the project netns | `{project}_{service}` | `127.0.0.1` |
| On the host | `{project}_{service}` only | `127.53.x.y` |

Wire apps with the short name in-guest (`DB_HOST=db`, `MAIL_HOST=mailpit`) and
the long name from host tools (`mysql -h laravel-nuxt_db`). Use the preferred
service port in both places.

`nealsd` writes `~/.local/state/neals/hosts` and mirrors `/run/neals/hosts`.
With the packaged install, `neals-hosts-sync.path` watches that mirror and
merges `/etc/hosts` as root (no manual sudo after setup). Fallback:

```bash
sudo neals hosts apply
# or: sudo neals hosts apply --from /run/neals/hosts
```

`neals hosts` shows the fragment; `neals doctor` checks the path unit and sync.
Override the system file path with `NEALS_HOSTS_FILE` (tests / custom setups).

## What Neals injects

On `neals up`, before processes start:

| `devenv.nix` | Environment |
|--------------|-------------|
| `services.redis.port = 6379` | `NEALS_REDIS_PORT=6379` (guest port) |
| `services.api-backend = { port = 8000; proxy = true; }` | `NEALS_API_BACKEND_PORT=8000` |
| UNIX sockets | `NEALS_RUNTIME` — bind socket files there |

Service names: uppercase, `-` → `_`. Apps must bind **exactly**
`127.0.0.1` at the guest port (not `0.0.0.0`).

`neals up` / `neals status` show **host** endpoints
(`demo_redis → 127.53.0.1:6379`).

Public URL shape (proxy services only):
`http://{service}.{project}.localhost[:http-port]`.

`neals bash` / `neals exec` enter the project's user, net, and mount namespaces,
so inside the shell the guest ports, short DNS names, and `/run` apply.

## Guest → host loopback

Each project's outbound network is a [`pasta`](https://passt.top) process
attached to its namespace: the guest sees the host's addresses and routes (so
VPNs, IPv6 and corporate DNS behave as on the host) and resolves names through
`169.254.1.1`, which pasta forwards to the host resolver. pasta does no port
forwarding of its own; host → guest traffic goes through `127.53.x.y`.

By default pasta runs with `--no-map-gw`: processes inside a project
**cannot** reach the host’s `127.0.0.1`. That keeps host-only listeners (local DBs, IDE debug ports,
agents) unreachable from the guest.

Neals itself does not need that path (traffic is host → guest via `127.53`
and the built-in HTTP proxy). Apps that must call **back** to something on the host loopback
(IDE debuggers, local callbacks) need an opt-in on **nealsd**:

```bash
# system daemon
sudo systemctl edit "nealsd@$USER"
```

```ini
[Service]
Environment=NEALS_ALLOW_HOST_LOOPBACK=1
```

```bash
sudo systemctl restart "nealsd@$USER"
# recreate the project netns so pasta picks it up
neals down <project> && neals up <project>
```

For an ad-hoc daemon, export `NEALS_ALLOW_HOST_LOOPBACK=1` before starting
`nealsd`. Truthy values: `1`, `true`, `yes`, `on`.

With the flag set, guests reach the host loopback as **`host.neals.internal`**
(same idea as Docker’s `host.docker.internal`), e.g. for Xdebug:

```nix
languages.php.ini = ''
  xdebug.client_host=host.neals.internal
  xdebug.client_port=9003
'';
```

The name resolves to `169.254.1.2`. pasta older than 2024-08 (e.g. Ubuntu
24.04's `passt`) has no `--map-host-loopback`: there it resolves to the guest's
**default gateway address** (the host's gateway when the project started),
and nealsd logs a note. Without the flag the name is not defined. `neals doctor` reports whether the running
daemon allows it.

## HTTP modes

| Mode | How | Listen | Browser URL |
|------|-----|--------|-------------|
| System | `nealsd@.service` | prefers `:80`, else `:2015`+ | no port if `:80` |
| Ad-hoc | CLI auto-start / `cargo run -p nealsd` | same preference (`:80` usually fails without CAP) | `:{port}` if not 80 |

Override with `NEALS_HTTP_ADDR` (no auto-fallback; `-` disables the proxy).

The proxy is part of `nealsd` (no external binary). It routes by `Host`, keeps
the original `Host` header, sets `X-Forwarded-For` / `-Proto` / `-Host`, and
tunnels upgrades (WebSocket). Plain HTTP/1.1 only, no TLS. A request for an
unknown host (or `http://localhost/`) lists the active routes; an upstream that
is not listening gets `502` with the target address.
