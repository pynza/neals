# Install

## Requirements

**Depends** (deb/rpm pull these in; otherwise install from the distro):

- Linux with systemd; unprivileged user namespaces enabled
- [`bubblewrap`](https://github.com/containers/bubblewrap) (`bwrap`)
- [`pasta`](https://passt.top) (package `passt`). Any version works; `--map-host-loopback`
  (pasta 2024-08+) gives the fixed `169.254.1.2` host address, see
  [services](services.md#guest--host-loopback)

**Needs on PATH** (not shipped by the package):

- [`nix`](https://nixos.org) and [`devenv`](https://devenv.sh) ≥ 2 (projects)
- For system (portless) mode: `127.0.0.1:80` free

**Tested with** (development baseline; nearby versions are usually fine —
check with `neals doctor` if something breaks):

| Package | Version |
|---------|---------|
| devenv | 2.3.0 |
| bubblewrap | 0.9.0 |
| passt (pasta) | 2024-02-20 (Ubuntu 24.04), 2026-07-16 |
| nix | 2.35.1 |

## Plug and play (deb / rpm)

From [GitHub Releases](https://github.com/pynza/neals/releases):

```bash
# Debian / Ubuntu (resolves Depends in one step)
sudo apt install ./neals_*_amd64.deb          # or *_arm64.deb

# Fedora / RHEL / openSUSE
sudo dnf install ./neals-*-1.x86_64.rpm       # or *.aarch64.rpm
```

`dpkg -i` / `rpm -i` also work; if Depends are missing, run
`sudo apt-get install -f` (or install `bubblewrap` + `passt` by hand).

Post-install asks `[Y/n]` to enable `nealsd@$SUDO_USER` (HTTP proxy on `:80`,
portless `http://{service}.{project}.localhost/`), `neals-hosts-sync.path`
(auto `/etc/hosts` aliases), and shell completion.
Overrides: `NEALS_DEB_SETUP=0` skip, `NEALS_DEB_SETUP=y` auto-yes
(also `NEALS_PKG_SETUP`).

```bash
NEALS_DEB_SETUP=0 sudo apt install ./neals_*_amd64.deb
sudo dpkg -r neals          # remove
sudo dpkg -P neals          # purge
sudo rpm -e neals
```

From this tree (no GitHub Release): `./contrib/packaging/install-local.sh`
builds a host-arch `.deb` and `dpkg -i`s it (`--reinstall` equivalent, same
`/usr` layout and postinst). Skip daemon setup with `NEALS_DEB_SETUP=0`.

Unit details: [contrib/systemd/README.md](../contrib/systemd/README.md).

### Upgrading

`neals` and `nealsd` talk over a versioned protocol. On upgrade the package
reloads systemd and `try-restart`s `nealsd@$USER` **if it was running**, so the
new binary is used right away (this stops running projects). If it was stopped,
it stays stopped: `sudo systemctl start "nealsd@$USER"` when you need it. The
enabled/disabled state is left untouched: an explicit `systemctl disable`
survives the upgrade, and only the first install enables the units. Local
`systemctl edit` drop-ins are preserved across upgrades.

Ad-hoc daemons have no package hooks; restart those by hand:

```bash
pkill nealsd   # auto-starts on next use
```

## Manual install (Arch / tarball / from source)

```bash
# Distro deps (Arch example):
sudo pacman -S bubblewrap passt

# From a release .tar.gz / .zip, or after cargo build --release:
install -m755 neals nealsd ~/.local/bin/
# or: sudo install -m755 neals nealsd /usr/local/bin/   # or /usr/bin/

sudo install -m644 contrib/systemd/nealsd@.service /etc/systemd/system/
sudo install -m644 contrib/systemd/neals-hosts-sync.{path,service} /etc/systemd/system/
# set ExecStart= to your binary paths if not /usr/local/bin/…
sudo systemctl daemon-reload
sudo systemctl enable --now "nealsd@$USER"
sudo systemctl enable --now neals-hosts-sync.path
```

The unit already includes `/home/%i/.nix-profile/bin` on `PATH` for nix-provided
`devenv`. If your home is not under `/home`, add a drop-in
(`systemctl edit nealsd@$USER`) with the real path:

```ini
[Service]
Environment=PATH=/var/home/USER/.nix-profile/bin:/usr/local/bin:/usr/bin:/bin
```

Autocomplete: bash via `/usr/share/bash-completion/completions/neals` if you
install that file, or add `neals completions bash|zsh|fish` to your shell rc.

Disable later:
`sudo systemctl disable --now "nealsd@$USER" neals-hosts-sync.path`.

## Development (ad-hoc)

```bash
nix develop
cargo build -p neals -p nealsd
export PATH="$PWD/target/debug:$PATH"
```

Ad-hoc mode auto-starts `nealsd` on first use. The HTTP proxy prefers `:80`, then
`:2015`, then the next free port — URLs need the port unless it got `:80`:
`http://api.demo.localhost:2015/`
