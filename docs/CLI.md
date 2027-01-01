# `asale` — the command line

[English] · [简体中文](CLI.zh-CN.md)

Asale's whole app lives in one service, `asaled`. The desktop window is a webview
over it, and so is any browser — which is why a machine with no desktop is not a
degraded install. It is **web mode**: put the service on a port, open the printed
URL from anywhere.

`asale` is the command that runs that service. It is installed alongside the
desktop app on every platform, and it is the *entire* install on a headless box.

```
# macOS / Linux
curl -fsSL https://asale.ai/dl/install.sh | sh
# Windows
irm https://asale.ai/dl/install.ps1 | iex
```

Re-run the same line to upgrade: it stops the service, replaces the binaries, and
starts it again if it had been running. Use `asale update` with a running daemon for signed updates.

---

## Quick start on a server

```sh
curl -fsSL https://asale.ai/dl/install.sh | sh
# start the service
asale start
# allow access from other machines, for good
asale expose on
# the URL to open — access token included
asale url
# come back automatically after a reboot
asale autostart enable
```

Open that URL in any browser and you have the full client: sign in, connect
subscriptions, turn the sell switches on, watch the wallet.

> **The token in that URL is the entire authorization.** Delete it from the URL
> and the service answers with its unlock page and nothing else — no app, no
> data. A browser that presents it is remembered for a day and then asked again.
>
> Anyone holding that token can read your credentials and spend your balance.
> Keep the port off the public internet — a firewall, a VPN address
> (`--bind 10.0.0.5:9700`), or a reverse proxy with TLS in front of it. On plain
> HTTP the token travels in the clear. To invalidate every URL you have handed
> out, delete `~/.asale/daemon.token` and restart the service.

Being reachable and being *reached* are different: the host firewall and, on a
cloud VM, the provider's security group still have to allow the port. A cloud
machine's public address lives on the provider's NAT rather than on any local
interface, so build that URL with `asale url --host <public-ip>`.

---

## Commands

| Command | What it does |
|---|---|
| `asale start` | Start the service in the background, wait for it, print its URL |
| `asale stop` | Stop it, giving it ten seconds to leave the market cleanly |
| `asale restart` | Both, keeping the address it was on |
| `asale status` | Running? On what port? Selling what? Autostart on? (`--json` for scripts) |
| `asale reset-client-id` | Generate a new device ID and signing key for the running local client |
| `asale logs [-f] [-n N]` | Show or follow the service log |
| `asale open` | Open the app in a browser, starting the service first if needed |
| `asale url` | Print the app URL without opening it |
| `asale expose on\|off\|status` | Who may reach the service — applied now, and kept across reboots |
| `asale desktop` | Launch the desktop app, if it is installed |
| `asale autostart enable\|disable\|status` | Register the service to start with the machine |
| `asale update` | Install a verified update manually |
| `asale uninstall [--purge --yes]` | Remove the service; `--purge` also deletes your data |
| `asale help [command]` | Everything, or one topic (`asale help web` is the headless guide) |

### Restore a backup on another machine

Run `asale reset-client-id` on the restored machine to print the old and new IDs. Use the OS user and data directory of the running `asaled`. If the service uses a custom port, pass `--port <n>`.

The command preserves your sign-in, subscription credentials, and selling settings. Active publishing disconnects and attempts to reconnect with the new ID. The platform keeps the old device record and its history. Run `asale status` to check the current ID and publishing state.

### Options

| Flag | Applies to | Meaning |
|---|---|---|
| `-b`, `--bind <ip:port>` | start / restart / autostart | Address to listen on (default `127.0.0.1:9700`) |
| `-p`, `--port <n>` | start / restart / expose | Change only the port |
| `-H`, `--host <ip>` | expose | Bind one interface only — e.g. a VPN address |
| `--host <name>` | url / open | Build the printed URL with this hostname |
| `--web` | start / restart | Listen on every interface — browser access from other machines |
| `-f`, `--foreground` | start | Run in this terminal instead of detaching (containers, debugging) |
| `--json` | status | Machine-readable output |

The address is remembered in `~/.asale/asaled.bind`, so a later `asale start` or
`asale restart` keeps whichever mode you chose.

### Environment

| Variable | Meaning |
|---|---|
| `ASALE_BIND` | Default bind address |
| `ASALE_DATA_DIR` | Where asale keeps its data (default `~/.asale`) |
| `ASALED_BIN` | Path to the `asaled` binary, if it is not next to `asale` or on `PATH` |
| `ASALE_AUTO_UPDATE=off` | Disable background program updates before launch |
| `ASALE_CLOAK=off` | Disable the seller module |

---

## Who can reach it

`--web` describes one launch. `asale expose` is the setting behind it: written
down, applied to the running service immediately, and pushed into the autostart
definition so a restart or a reboot cannot quietly undo it.

```sh
# every interface, port unchanged
asale expose on
# and move it
asale expose on --port 8080
# one interface only — a VPN address
asale expose on --host 10.0.0.5
# back to 127.0.0.1
asale expose off
# where it listens, and who can get there
asale expose status
```

`on` starts the service if it is stopped, since being reachable is the point of
asking. `off` does not — it only narrows what an already-running service
accepts. Either way the service is restarted only when the address actually
changes, so re-running `expose on` will not drop a session that is mid-sale.

Two things it deliberately does not touch: `ASALE_BIND` outranks the stored
setting, so if that variable is set the command refuses rather than pretending
to have worked; and the firewall is not asale's to open.

### The case for leaving it off

When the browser is your own, an SSH tunnel beats opening the port — the link is
already encrypted, so the token never crosses the network in the clear:

```sh
# leave this running
ssh -N -L 9800:127.0.0.1:9700 user@your-server
# the URL, token included
ssh user@your-server 'asale url'
```

Open that URL with the port changed to `9800` — the desktop app may already hold
9700 on your own machine.

`expose on` is for what a tunnel cannot cover: a shared team box, a phone, a
machine with no SSH client.

---

## Autostart

`asale autostart enable` registers the **headless service** with the mechanism
each platform's users would look in to remove it:

| Platform | Mechanism |
|---|---|
| macOS | a LaunchAgent at `~/Library/LaunchAgents/ai.asale.asaled.plist` |
| Linux | a systemd unit — `--user` normally, system-wide when run as root; user units also get lingering enabled so they survive logout |
| Windows | a Task Scheduler boot task that starts the background service under the current Windows account before sign-in |

This is **not** the same switch as the desktop app's "launch at login", which
starts the window. On a server you want this one; on a laptop you probably want
that one. They can both be on.

On Windows Server, open an administrator PowerShell under the Windows account
that already runs Asale. Run `asale autostart enable` and enter that account's
password at the prompt. Task Scheduler stores the credential and runs the task
about 30 seconds after Windows starts. The task uses the existing Asale data
directory and saved bind address. Registration removes the old CLI sign-in
entry if present. Re-run `asale autostart enable` after changing the account password.

Check registration with `asale autostart status`. To verify the boot trigger,
reboot and check the configured remote URL or the device's online status before
signing into Windows. The task also supports a manual run in Task Scheduler as
`AsaleClient-<account SID>`. Quit the desktop app and stop any existing daemon
before testing a manual run. Read startup logs with `asale logs`.

On Windows the task reads `asaled.bind` on each launch. On macOS and Linux
`asale expose` also rewrites the bind address in the boot definition.

---

## Exit codes

`0` success · `1` failed · `2` bad usage · `3` `asale status` ran fine and the
service is **not** running. That last one is what a monitoring check should look
at:

```sh
asale status >/dev/null || echo "asale is down on $(hostname)"
```

---

## Where things are

| Path | What |
|---|---|
| `~/.asale/asale.db` | The local database |
| `~/.asale/daemon.token` | The access token, mode 0600 |
| `~/.asale/asaled.log` | Service output — where `asale logs` reads from |
| `~/.asale/asaled.pid` | PID of a service started by `asale start` |
| `~/.asale/asaled.bind` | The address the last start used |

`asale uninstall` leaves all of it alone unless you add `--purge --yes`. The
device identity in there is what this machine's market reputation is attached to,
so deleting it means starting over as a new device.

---

## When the service is not ours to control

If the port answers but `asale stop` says the service was not started by this CLI,
the desktop app is running it **inside itself** — that is by design, one daemon per
machine. Quit the app from its tray icon and the port frees up.

---

## Building it yourself

Prebuilt binaries are macOS (universal), Windows x86_64, and Linux x86_64 and
arm64. On any other architecture — a riscv64 server, for instance — build the
pair from source:

```sh
git clone https://github.com/asale-ai/asale && cd asale
# fill in ASALE_QUOTA_PUBKEY, see the file
cp .env.package.example .env.package
./scripts/package.sh --cli-only
```

That produces `asale-cli-<version>-<platform>.tar.gz` containing `asale` and
`asaled`. Neither links webkit or GTK, so this works on a machine with no
graphical libraries installed at all. See
[Development · Packaging](DEVELOPMENT.md#packaging).

[Update controls and Cloak](update-security.md)
