# Neals

Local platform orchestrator for [devenv](https://devenv.sh) projects.

https://github.com/user-attachments/assets/f93dfff4-c790-49d3-97dc-eaf521f60ded

Neals runs each project in its own network namespace, gives each TCP service a
dedicated `127.53.x.y` host address (preferred ports without collisions),
reverse-proxies into guest `127.0.0.1` binds, and exposes selected HTTP
services at `{service}.{project}.localhost` via a built-in proxy — with hybrid DNS
names (`db` in-guest, `{project}_db` on the host), multiplexed process logs,
and a project shell in the same namespace.

## Install

Linux + systemd. Needs `bwrap`, `pasta` (passt), [nix](https://nixos.org),
and [devenv](https://devenv.sh) ≥ 2 on `PATH`. Tested-with versions: [docs/install.md](docs/install.md#requirements).

From [GitHub Releases](https://github.com/pynza/neals/releases):

```bash
# Debian / Ubuntu
sudo apt install ./neals_*_amd64.deb          # or *_arm64.deb

# Fedora / RHEL / openSUSE
sudo dnf install ./neals-*-1.x86_64.rpm       # or *.aarch64.rpm
```

Post-install can enable `nealsd@$USER` (HTTP proxy on `:80`) and shell completion.
Manual / Arch / ad-hoc / packaging details: [docs/install.md](docs/install.md).

## Quick start

In a project with `devenv.nix`:

```nix
{ pkgs, lib, ... }: {
  imports = [
    ({ lib, ... }: {
      options.neals = lib.mkOption {
        type = lib.types.attrs;
        default = { };
      };
    })
  ];

  neals = {
    name = "demo";
    services = {
      redis.port = 6379;                      # private TCP (not proxied)
      api = { port = 8000; proxy = true; };   # http://api.demo.localhost
      backend.socket = "backend.sock";        # UNIX under NEALS_RUNTIME, proxied
    };
  };

  # Neals allocates + injects env; the process must bind that port:
  # processes.redis.exec = ''exec redis-server --port "$NEALS_REDIS_PORT" --bind 127.0.0.1'';
}
```

Wire the app yourself (Neals does **not** edit `.env`):

```dotenv
REDIS_HOST=redis
REDIS_PORT=${NEALS_REDIS_PORT}
```

From the host: `redis-cli -h demo_redis` (packaged install auto-updates
`/etc/hosts` via `neals-hosts-sync.path`).

```bash
neals init             # skip if the neals block is already there
neals register
neals doctor
neals up demo          # prints routes, then follows process logs
# Ctrl+Q detach · Ctrl+B shell · Ctrl+C / X stop
neals status
neals bash demo        # same netns (project must be up)
neals down demo
```

More layouts: [docs/examples/](docs/examples/). Guest vs host ports, proxy
rules, and env injection: [docs/services.md](docs/services.md).

## Docs

| | |
|--|--|
| [Install](docs/install.md) | Requirements, deb/rpm, manual, ad-hoc |
| [Usage](docs/usage.md) | Commands, logs, refresh, `bash` / `exec`, paths |
| [Services](docs/services.md) | `neals.services`, env, HTTP modes |
| [Examples](docs/examples/) | Reference `devenv.nix` snippets |
| [Develop](docs/develop.md) | Build, test, releases |
| [Agent skill](docs/agent-skills/neals/) | Portable skill for coding agents ([agentskills.io](https://agentskills.io)) — `neals skill install` (Claude Code, Codex, Cursor, OpenCode, Gemini CLI, Copilot) |
