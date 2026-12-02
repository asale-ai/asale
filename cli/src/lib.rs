//! `asale` — the command line for the asale client.
//!
//! Why this exists: every bit of asale's logic lives in `asaled`, and both the
//! desktop app and any browser are thin frontends over it. On a machine with no
//! desktop — a rented GPU box, a home server, a VPS whose only job is to sell
//! idle subscription quota — there is nothing to click, and the app was
//! previously unreachable there even though the daemon it needs runs fine. This
//! binary is that missing half: start the service, put it on a port, register it
//! with the init system, and check on it.
//!
//! It is deliberately a *service* CLI, not a second copy of the app. Selling,
//! buying, prices, the wallet — all of that is one HTTP surface away and already
//! has a UI in four languages; reimplementing it here would mean two places to
//! keep correct. So the rule this file follows is: manage the process, then hand
//! the user the URL.
//!
//! Layout: [`service`] runs the daemon, [`autostart`] registers it with the OS,
//! [`http`] is the loopback client both use, [`paths`] knows where things live.

pub mod autostart;
pub mod auto_update;
pub mod http;
pub mod paths;
pub mod service;

use anyhow::{bail, Result};
use std::process::ExitCode;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Where `asale update` re-runs the installer from. Overridable so a mirror or
/// a staging site can be pointed at without a rebuild.
fn install_base() -> String {
    std::env::var("ASALE_DL_BASE").unwrap_or_else(|_| "https://asale.ai/dl".into())
}

pub fn main(args: Vec<String>) -> ExitCode {
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            // One line per cause, so an anyhow chain reads as an explanation
            // rather than as one long sentence with colons in it.
            eprintln!("asale: {e}");
            for cause in e.chain().skip(1) {
                eprintln!("       {cause}");
            }
            ExitCode::from(1)
        }
    }
}

fn run(args: &[String]) -> Result<u8> {
    let mut it = args.iter().map(String::as_str).peekable();
    let cmd = it.next().unwrap_or("");
    let rest: Vec<&str> = it.collect();

    match cmd {
        "" => {
            print_help(None);
            Ok(0)
        }
        "-h" | "--help" | "help" => {
            print_help(rest.first().copied());
            Ok(0)
        }
        "-V" | "--version" | "version" => {
            println!("asale {VERSION}");
            Ok(0)
        }
        "start" | "up" => cmd_start(&rest),
        "stop" | "down" => cmd_stop(),
        "restart" => cmd_restart(&rest),
        "status" | "st" => cmd_status(&rest),
        "reset-client-id" => cmd_reset_client_id(&rest),
        "logs" | "log" => cmd_logs(&rest),
        "url" => cmd_url(&rest),
        "open" | "web" => cmd_open(&rest),
        "expose" | "public" | "access" => cmd_expose(&rest),
        "desktop" | "app" => {
            service::open_desktop()?;
            println!("Opening the Asale desktop app…");
            Ok(0)
        }
        "autostart" | "boot" => cmd_autostart(&rest),
        // The two shapes people reach for before reading the help.
        "enable" | "disable" => {
            let mut with_action = vec![cmd];
            with_action.extend_from_slice(&rest);
            cmd_autostart(&with_action)
        }
        "autoupdate" => auto_update::configure(&rest),
        "update" | "upgrade" => cmd_update(),
        "uninstall" => cmd_uninstall(&rest),
        other => {
            eprintln!("asale: unknown command `{other}`\n");
            print_help(None);
            Ok(2)
        }
    }
}

// ── flag plumbing ──────────────────────────────────────────────────────────
//
// A hand-rolled parser rather than clap: nine commands with four flags between
// them is not worth a dependency, and the error messages here can say what to
// do instead of printing a usage block.

fn flag_value<'a>(args: &[&'a str], names: &[&str]) -> Result<Option<&'a str>> {
    let mut i = 0;
    while i < args.len() {
        if names.contains(&args[i]) {
            return match args.get(i + 1) {
                Some(v) if !v.starts_with('-') => Ok(Some(v)),
                _ => bail!("{} needs a value", args[i]),
            };
        }
        i += 1;
    }
    Ok(None)
}

fn has_flag(args: &[&str], names: &[&str]) -> bool {
    args.iter().any(|a| names.contains(a))
}

/// The bind address a command should act on, from `--bind` / `--port`.
fn bind_from(args: &[&str]) -> Result<Option<String>> {
    let explicit = flag_value(args, &["--bind", "-b"])?;
    if let Some(p) = flag_value(args, &["--port", "-p"])? {
        let port: u16 = p.parse().map_err(|_| anyhow::anyhow!("--port must be a number 1-65535, got `{p}`"))?;
        return Ok(Some(service::bind_with_port(explicit, port)));
    }
    // `--web` / `--remote`: shorthand for "serve this to other machines", the
    // whole point of the headless install, so it should not require knowing
    // that 0.0.0.0 is how you spell it.
    if has_flag(args, &["--web", "--remote", "--all-interfaces"]) {
        let base = service::resolve_bind(explicit);
        let port = base.rsplit_once(':').map(|(_, p)| p.to_string()).unwrap_or_else(|| "9700".into());
        return Ok(Some(format!("0.0.0.0:{port}")));
    }
    Ok(explicit.map(str::to_string))
}

// ── commands ───────────────────────────────────────────────────────────────

fn cmd_start(args: &[&str]) -> Result<u8> {
    let bind = bind_from(args)?;
    if has_flag(args, &["--foreground", "-f"]) {
        let code = service::run_foreground(bind.as_deref())?;
        return Ok(code.clamp(0, 255) as u8);
    }
    let out = service::start(bind.as_deref())?;
    if out.already_running {
        println!("The Asale service is already running.");
    } else {
        println!("Asale service started.");
    }
    print_access(&out.bind);
    Ok(0)
}

fn cmd_stop() -> Result<u8> {
    match service::stop()? {
        service::StopOutcome::Stopped => {
            println!("Asale service stopped.");
            Ok(0)
        }
        service::StopOutcome::NotRunning => {
            println!("The Asale service is not running.");
            Ok(0)
        }
        service::StopOutcome::Foreign => {
            // Not an error: the daemon is up and healthy, it just is not ours to
            // signal. Saying "stopped" here would be a lie the user acts on.
            println!(
                "Something is already serving on {}, but it was not started by `asale start`.\n\
                 If that is the Asale desktop app, quit it from the tray icon — it runs the\n\
                 service inside itself.",
                service::resolve_bind(None)
            );
            Ok(1)
        }
    }
}

fn cmd_restart(args: &[&str]) -> Result<u8> {
    let bind = bind_from(args)?;
    if let service::StopOutcome::Foreign = service::stop()? {
        println!(
            "Refusing to restart: the service on {} was not started by this CLI\n\
             (most likely the desktop app runs it in-process). Quit that first.",
            service::resolve_bind(None)
        );
        return Ok(1);
    }
    let out = service::start(bind.as_deref())?;
    println!("Asale service restarted.");
    print_access(&out.bind);
    Ok(0)
}

fn cmd_status(args: &[&str]) -> Result<u8> {
    let s = service::status();
    let listener = s.listener.map(|addr| addr.to_string());
    let bind = listener.as_deref().unwrap_or(&s.configured_bind);
    if has_flag(args, &["--json"]) {
        let doc = serde_json::json!({
            "running": s.running,
            "bind": bind,
            "configured_bind": s.configured_bind,
            "listener": listener,
            "pid": s.pid,
            "external": s.foreign,
            "version": s.version,
            "data_dir": paths::data_dir().display().to_string(),
            "url": service::web_url(bind, None),
            "public": listener.as_deref().is_some_and(service::is_remote),
            "autostart": s.autostart.describe(),
            "client": s.client,
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(if s.running { 0 } else { 3 });
    }

    println!("Asale client service");
    let state = if !s.running {
        "stopped".to_string()
    } else if let Some(pid) = s.pid {
        format!("running (pid {pid})")
    } else {
        "running (started outside this CLI — desktop app?)".to_string()
    };
    row("state", &state);
    print_listener(&s);
    if s.running {
        row("web ui", &service::web_url(bind, None));
    }
    row("data dir", &paths::data_dir().display().to_string());
    if let Some(v) = &s.version {
        row("version", &format!("asaled {v} · asale {VERSION}"));
    } else {
        row("version", &format!("asale {VERSION}"));
    }
    row("autostart", &s.autostart.describe());

    // The daemon's own view of whether being up is currently worth anything.
    // Absent when the token could not be read, which is a real state too: the
    // service is up but this CLI cannot authenticate to it.
    match &s.client {
        Some(c) => {
            let publish = c["publish_state"].as_str().unwrap_or("offline");
            let selling = c["selling"].as_array().map(|a| a.len()).unwrap_or(0);
            let total = c["accounts_total"].as_u64().unwrap_or(0);
            let lanes = c["lanes_selling"].as_u64().unwrap_or(0);
            let blocked = c["lanes_blocked"].as_u64().unwrap_or(0);
            let signed_in = c["signed_in"].as_bool().unwrap_or(false);
            if let Some(device_id) = c["device_id"].as_str() {
                row("client id", device_id);
            }
            row("account", if signed_in { "signed in" } else { "not signed in — open the web UI to sign in" });
            row(
                "selling",
                &format!("{publish} · {selling}/{total} accounts · {lanes} lanes serving{}",
                    if blocked > 0 { format!(" · {blocked} blocked") } else { String::new() }),
            );
            let buying = c["buying"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            row("buying", if buying.is_empty() { "nothing routed through the proxy" } else { buying.as_str() });
            if let Some(line) = reputation_line(&c["reputation"]) {
                row("reputation", &line);
            }
        }
        None if s.running => row("note", "could not read the service token — try again as the user that owns ~/.asale"),
        None => {}
    }

    // Last, and outside the aligned rows, because it is the one thing here that
    // means "nothing above this is working" — a row would let it scroll past as
    // just another field.
    if let Some(c) = &s.client {
        if let Some(block) = upgrade_block(&c["upgrade"]) {
            println!("\n{block}");
        }
    }

    if !s.running {
        println!("\nStart it with:  asale start");
    }
    Ok(if s.running { 0 } else { 3 })
}

/// The reputation row, or `None` when the gateway has not reported a standing.
///
/// This is the quietest way for a seller to earn nothing: connected, lanes
/// declared, console saying "selling", and no request ever arrives because the
/// score is under the floor matching applies. Only the gateway knows both
/// numbers, so before it has said anything (an older gateway, or a session that
/// has not declared supply yet) there is nothing to print — and printing a
/// reassuring "ok" from no data would be worse than silence.
fn reputation_line(v: &serde_json::Value) -> Option<String> {
    let (score, min) = (v["score"].as_i64()?, v["min_score"].as_i64()?);
    if v["blocked"].as_bool().unwrap_or(false) {
        return Some(format!(
            "{score} — under the matching floor of {min}, so nothing is routed here"
        ));
    }
    // A zero floor is a deployment that does not gate on reputation at all;
    // "700 (floor 0)" reads like a setting the user should worry about.
    Some(match min {
        0 => format!("{score}"),
        _ => format!("{score} — above the matching floor of {min}"),
    })
}

/// The "this build is too old to trade" block, or `None` while the platform is
/// happy with us.
///
/// The desktop shell answers this with a banner and a one-click update. A
/// headless install has neither, and the refusal reaches it in the two places
/// least likely to be read: a `tracing::warn` in the publisher's reconnect loop,
/// and an HTTP status inside a proxied request. So the same fact is stated here,
/// with the command that fixes it — `asale update` re-runs the installer, which
/// is the headless equivalent of that button.
fn upgrade_block(v: &serde_json::Value) -> Option<String> {
    let current = v["current"].as_str().unwrap_or("");
    if current.is_empty() {
        return None;
    }
    let min = v["min"].as_str().unwrap_or("");
    // Which path was refused decides what has already stopped working; a seller
    // and a buyer read the same refusal as two different symptoms.
    let what = match v["path"].as_str().unwrap_or("") {
        "sell" => "This build can no longer sell: the platform refused its market session as too old.",
        "buy" => "This build can no longer buy: the platform refused its requests as too old.",
        _ => "The platform has refused this build as too old to trade.",
    };
    let versions = if min.is_empty() {
        // An older gateway answers 426 without naming a floor. Saying "needs "
        // followed by nothing would read as a bug in this output.
        format!("  This build is {current}.")
    } else {
        format!("  This build is {current}; the platform requires {min} or newer.")
    };
    Some(format!("!! {what}\n{versions}\n  Upgrade with:  asale update"))
}

fn cmd_reset_client_id(args: &[&str]) -> Result<u8> {
    if has_flag(args, &["--help", "-h"]) {
        print_help(Some("reset-client-id"));
        return Ok(0);
    }
    let bind = match args {
        [] => service::resolve_bind(None),
        ["--bind" | "-b", arg] => arg.to_string(),
        ["--port" | "-p", port] => {
            let port: u16 = port.parse()?;
            if port == 0 {
                bail!("--port must be between 1 and 65535");
            }
            service::bind_with_port(None, port)
        }
        _ => {
            eprintln!("Usage: asale reset-client-id [--bind ip:port | --port n]");
            return Ok(2);
        }
    };
    let bind: std::net::SocketAddr = bind.parse()
        .map_err(|_| anyhow::anyhow!("invalid asaled bind address {bind}"))?;
    let addr = http::dial_addr(&bind.to_string());
    // The access token comes from this machine. A specific LAN bind is fine
    // as long as its address also belongs to this machine.
    if !addr.ip().is_loopback() && std::net::TcpListener::bind((addr.ip(), 0)).is_err() {
        bail!("{addr} is not a local address. Run the command on the machine hosting asaled.");
    }
    let token = paths::read_token().ok_or_else(|| {
        anyhow::anyhow!("could not read {}. Start the service or use its OS user and ASALE_DATA_DIR.", paths::token_file().display())
    })?;
    let reply = http::rpc(addr, "reset_client_id", &token, std::time::Duration::from_secs(15))
        .ok_or_else(|| anyhow::anyhow!("no response from asaled at {addr}. Check the service and its bind address, then run asale status to check the ID before retrying."))?;
    if reply.status == 401 {
        bail!("asaled rejected the token. Use the OS user and ASALE_DATA_DIR of the running service.");
    }
    let result = reply.json().unwrap_or_default();
    if result["key"].as_str() == Some("errors.daemon.unknownCommand") {
        bail!("the running asaled does not support reset-client-id. Update and restart asaled.");
    }
    if reply.status != 200 {
        let message = result["error"].as_str().unwrap_or("unexpected response");
        bail!("client ID reset failed (HTTP {}): {message}", reply.status);
    }
    let (Some(previous), Some(current)) = (result["previous_device_id"].as_str(), result["device_id"].as_str()) else {
        bail!("asaled returned an unexpected response. Run asale status to check the ID before retrying.");
    };
    println!("Client ID changed from {previous} to {current}.");
    Ok(0)
}

fn cmd_logs(args: &[&str]) -> Result<u8> {
    let n = match flag_value(args, &["-n", "--lines"])? {
        Some(v) => v.parse().map_err(|_| anyhow::anyhow!("-n must be a number, got `{v}`"))?,
        None => 40,
    };
    service::logs(n, has_flag(args, &["-f", "--follow"]))?;
    Ok(0)
}

fn cmd_url(args: &[&str]) -> Result<u8> {
    let bind = service::resolve_bind(bind_from(args)?.as_deref());
    println!("{}", service::web_url(&bind, flag_value(args, &["--host"])?));
    Ok(0)
}

fn cmd_open(args: &[&str]) -> Result<u8> {
    let bind = service::resolve_bind(bind_from(args)?.as_deref());
    // Opening a browser at a dead port shows an error page and teaches the user
    // nothing, so bring the service up first — that is what they meant.
    if !http::healthy(http::dial_addr(&bind)) {
        let out = service::start(Some(&bind))?;
        println!("Asale service started on {}.", out.bind);
    }
    let url = service::web_url(&bind, flag_value(args, &["--host"])?);
    service::open_url(&url)?;
    println!("Opened {url}");
    Ok(0)
}

/// The address `asale expose` should switch to, given where the install is now.
///
/// The port is carried over rather than reset, so opening an install that was
/// moved to 8080 does not silently put it back on 9700. `--host` is the setting
/// the on/off switch cannot express: bound to one specific interface — a VPN or
/// private-network address — which is remote enough to be useful and narrow
/// enough not to be on the internet.
fn exposed_bind(current: &str, public: bool, port: Option<u16>, host: Option<&str>) -> String {
    let port = match port {
        Some(p) => p.to_string(),
        None => current.rsplit_once(':').map(|(_, p)| p.to_string()).unwrap_or_else(|| "9700".into()),
    };
    let host = match (host, public) {
        (Some(h), _) => h.to_string(),
        (None, true) => "0.0.0.0".into(),
        (None, false) => "127.0.0.1".into(),
    };
    // A bare IPv6 literal has colons of its own; without brackets the port
    // appended below would just look like another group.
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host };
    format!("{host}:{port}")
}

/// `asale expose <on | off | status>` — who is allowed to reach the web UI.
///
/// This exists because "make it reachable from my laptop" was previously a fact
/// about how the service happened to be started (`asale start --web`), which a
/// plain `asale restart`, a reboot, or the autostart definition could each undo
/// independently. Here it is a setting: written down, applied to the running
/// service, and pushed into the boot definition so it survives the reboot.
fn cmd_expose(args: &[&str]) -> Result<u8> {
    let action = args.first().copied().unwrap_or("status");
    let rest = if args.is_empty() { args } else { &args[1..] };

    let public = match action {
        "on" | "enable" | "yes" | "open" => true,
        "off" | "disable" | "no" | "local" => false,
        "status" | "show" => return cmd_expose_status(),
        other => bail!("unknown expose action `{other}` (on | off | status)"),
    };

    let port = match flag_value(rest, &["--port", "-p"])? {
        Some(v) => Some(v.parse::<u16>().map_err(|_| anyhow::anyhow!("--port must be a number 1-65535, got `{v}`"))?),
        None => None,
    };
    let host = flag_value(rest, &["--host", "-H"])?;
    if host.is_some() && !public {
        bail!("--host only makes sense with `expose on`; `expose off` is always 127.0.0.1");
    }
    // C5: the service speaks plain HTTP, and the token travels in it. Binding
    // one *public* interface on purpose is the one shape that is neither "this
    // machine" nor "my LAN/VPN", so it has to be said twice.
    if let Some(h) = host.filter(|h| public && !host_is_private(h)) {
        if !has_flag(rest, &["--i-know", "--i-know-what-i-am-doing"]) {
            bail!(
                "`{h}` is not a loopback, private-network or link-local address.\n\
                 The service speaks plain HTTP: anyone who can sniff that network can\n\
                 read the token and then your credentials and balance. Put a reverse\n\
                 proxy with TLS in front of it, or reach it through an SSH tunnel.\n\
                 To bind it there anyway, repeat the command with --i-know."
            );
        }
    }

    let current = service::resolve_bind(None);
    let bind = exposed_bind(&current, public, port, host);

    // The setting lives in a file, and the environment outranks it. Applying the
    // change and then having it not take effect is worse than not applying it.
    if let Ok(env) = std::env::var("ASALE_BIND") {
        let env = env.trim().to_string();
        if !env.is_empty() && env != bind {
            bail!(
                "ASALE_BIND is set to `{env}`, and it wins over this setting — the service\n\
                 would come back on that address anyway.\n\
                 Unset it (or change it to `{bind}`) where it is defined, then run this again."
            );
        }
    }

    // C7: every URL handed out while the port was open carried the token.
    // Closing the port is when they should stop working, so the file goes
    // *before* the restart below and the service comes back with a fresh one
    // (`load_or_create_token`). Only when the port really was open: retiring
    // the token under a service that stays running would lock its own UI out.
    let retired = !public && service::is_remote(&current) && {
        match std::fs::remove_file(paths::token_file()) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                println!("Could not retire the access token ({e}); delete {} by hand.", paths::token_file().display());
                false
            }
        }
    };

    // The boot definition holds its own copy of the address, so leaving it alone
    // would make this change last exactly until the next reboot.
    let registered = matches!(autostart::state(), autostart::State::Enabled { .. });
    let moved_by_init = if registered { autostart::rebind(&bind)? } else { false };

    if moved_by_init {
        println!("Now listening on {bind}.");
    } else {
        match service::rebind(&bind, public)? {
            service::Rebind::Unchanged => println!("Already listening on {bind} — left it running."),
            service::Rebind::Restarted => println!("Service restarted on {bind}."),
            service::Rebind::Started => println!("Service started on {bind}."),
            service::Rebind::Saved => println!("Saved. The service is not running; the next `asale start` uses {bind}."),
            service::Rebind::Foreign => {
                println!(
                    "Saved {bind}. The running service was not started by this CLI.\n\
                     If the desktop app owns the listener, quit it from the tray icon and reopen it.\n\
                     To run without the desktop app, quit it and run `asale start`."
                );
                return Ok(1);
            }
        }
    }
    if registered {
        row("boot", &format!("autostart definition updated to {bind}"));
    }

    if public {
        print_access(&bind);
        println!(
            "\nThis is plain HTTP: the token — and with it your credentials and balance — is\n\
             readable by anyone on the path. Keep the port off the internet (firewall, or a\n\
             VPN address with --host), and if it must be public put a reverse proxy with\n\
             TLS in front of it or reach it through an SSH tunnel."
        );
        let port = bind.rsplit_once(':').map(|(_, p)| p).unwrap_or("9700");
        println!(
            "\nTwo things outside asale can still block it:\n  \
             - this machine's firewall  (ufw allow {port}/tcp · firewall-cmd --add-port={port}/tcp)\n  \
             - your provider's security group, on a cloud VM — the public address is on their\n    \
               NAT, so open the port there too and use `asale url --host <public-ip>`."
        );
    } else {
        println!("Only this machine can reach the service now.");
        if retired {
            println!("The access token was retired; the restarted service issued a new one.");
        }
    }
    Ok(0)
}

/// Whether `host` is an address only this machine, its LAN or a VPN can reach:
/// loopback, RFC 1918, link-local, IPv6 ULA. A hostname is not an address and
/// is not trusted to be one.
fn host_is_private(host: &str) -> bool {
    let host = host.trim_matches(|c| c == '[' || c == ']');
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00 || (ip.segments()[0] & 0xffc0) == 0xfe80
        }
        Err(_) => false,
    }
}

fn print_listener(status: &service::Status) {
    let listener = status.listener.map(|addr| addr.to_string());
    if let Some(bind) = listener.as_deref() {
        row("listening", bind);
        row(
            "access",
            if service::is_remote(bind) {
                "public — any machine that can reach this port"
            } else {
                "local only (open it up with `asale expose on`)"
            },
        );
    } else if status.running {
        row("listening", "unknown — the running service did not report its address");
    }
    if listener.as_deref() != Some(status.configured_bind.as_str()) {
        row("configured bind", &status.configured_bind);
    }
}

fn cmd_expose_status() -> Result<u8> {
    let status = service::status();
    print_listener(&status);
    let bind = status.listener.map(|addr| addr.to_string());
    if let autostart::State::Enabled { mechanism, .. } = status.autostart {
        row("boot", &mechanism);
    }
    if let Some(bind) = bind.filter(|bind| service::is_remote(bind)) {
        if let Some(ip) = service::lan_ip() {
            row("from lan", &service::web_url(&bind, Some(&ip.to_string())));
        }
    }
    Ok(0)
}

fn cmd_autostart(args: &[&str]) -> Result<u8> {
    match args.first().copied().unwrap_or("status") {
        #[cfg(windows)]
        "launch" => autostart::launch(&args[1..]),
        "enable" | "on" => {
            let st = autostart::enable(bind_from(&args[1..])?.as_deref())?;
            match &st {
                autostart::State::Enabled { mechanism, path } => {
                    println!("Autostart enabled via {mechanism}.");
                    row("definition", path);
                    row("listening", &service::resolve_bind(None));
                    println!(
                        "\nThis starts the headless service at boot. The desktop app's own\n\
                         \"launch at login\" switch is separate — it starts the window."
                    );
                }
                other => println!("{}", other.describe()),
            }
            Ok(0)
        }
        "disable" | "off" => {
            autostart::disable()?;
            println!("Autostart disabled. The service keeps running until `asale stop`.");
            Ok(0)
        }
        "status" => {
            let st = autostart::state();
            println!("autostart: {}", st.describe());
            if let autostart::State::Enabled { path, .. } = st {
                row("definition", &path);
            }
            Ok(0)
        }
        other => {
            bail!("unknown autostart action `{other}` (enable | disable | status)")
        }
    }
}

fn cmd_update() -> Result<u8> {
    let base = install_base();
    // The installer is the single place that knows how to place files on each
    // platform, so updating re-runs it rather than reimplementing half of it.
    if cfg!(windows) {
        let cmd = format!("irm {base}/install.ps1 | iex");
        println!("Running the online installer…\n  {cmd}");
        let st = std::process::Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &cmd])
            .status()?;
        return Ok(if st.success() { 0 } else { 1 });
    }
    let fetch = if paths::which("curl").is_some() {
        format!("curl -fsSL {base}/install.sh")
    } else if paths::which("wget").is_some() {
        format!("wget -qO- {base}/install.sh")
    } else {
        bail!("neither curl nor wget is available; download {base}/install.sh and run it yourself");
    };
    println!("Running the online installer…\n  {fetch} | sh");
    let st = std::process::Command::new("sh").arg("-c").arg(format!("{fetch} | sh")).status()?;
    Ok(if st.success() { 0 } else { 1 })
}

fn cmd_uninstall(args: &[&str]) -> Result<u8> {
    let purge = has_flag(args, &["--purge"]);
    let yes = has_flag(args, &["--yes", "-y"]);
    let data = paths::data_dir();

    if purge && !yes {
        // `~/.asale` is not a cache: it holds the encrypted secret store with
        // the subscription credentials and the device identity this machine's
        // reputation is attached to. Deleting it is not undoable, so it takes a
        // second flag rather than a prompt no piped installer could answer.
        bail!(
            "--purge deletes {} — the local database, the device identity and the\n\
             encrypted credential store. Re-add --yes if that is what you want.",
            data.display()
        );
    }

    let _ = service::stop();
    #[cfg(windows)]
    autostart::disable()?;
    #[cfg(not(windows))]
    let _ = autostart::disable();
    println!("Service stopped and autostart removed.");

    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for path in [paths::find_asaled(), std::env::current_exe().ok()].into_iter().flatten() {
        match std::fs::remove_file(&path) {
            Ok(()) => removed.push(path.display().to_string()),
            Err(e) => kept.push(format!("{} ({e})", path.display())),
        }
    }
    for r in &removed {
        row("removed", r);
    }
    for k in &kept {
        row("left behind", k);
    }
    if !kept.is_empty() {
        println!(
            "\nSome files could not be removed — on Windows a running executable cannot\n\
             delete itself, and a system directory needs an administrator. Delete them by hand."
        );
    }

    if purge {
        std::fs::remove_dir_all(&data).ok();
        row("removed", &data.display().to_string());
    } else {
        println!("\nYour data is still in {} (use --purge --yes to delete it).", data.display());
    }
    println!("The desktop app, if installed, is removed the usual way for your system.");
    Ok(0)
}

// ── output ─────────────────────────────────────────────────────────────────

fn row(k: &str, v: &str) {
    println!("  {k:<11}{v}");
}

/// The two lines a user actually needs after the service comes up: where the app
/// is, and — in web mode — the fact that the token is now the only thing between
/// the network and their wallet.
fn print_access(bind: &str) {
    row("web ui", &service::web_url(bind, None));
    if service::is_remote(bind) {
        let port = bind.rsplit_once(':').map(|(_, p)| p).unwrap_or("9700");
        // A usable URL when this host is on the network the user is on, and the
        // command to build one when it is not — a cloud VM's public address is
        // on the provider's NAT and cannot be read from here.
        match service::lan_ip() {
            Some(ip) => row("from lan", &service::web_url(bind, Some(&ip.to_string()))),
            None => row("remote", &format!("http://<this-host>:{port}/#token=<token from the URL above>")),
        }
        row("elsewhere", "asale url --host <this machine's public address>");
        println!(
            "\nThis service is reachable from other machines. The token in that URL is the\n\
             only thing protecting it — it can spend your balance and read your credentials.\n\
             Keep the port behind a firewall or a reverse proxy with TLS, and do not paste\n\
             the URL anywhere shared."
        );
    }
    if !paths::has_desktop() {
        println!("\nNo desktop session detected — web mode is the right mode here.");
        println!("Survive a reboot with:  asale autostart enable");
    }
}

fn print_help(topic: Option<&str>) {
    if let Some(t) = topic {
        if let Some(text) = help_topic(t) {
            println!("{text}");
            return;
        }
        println!("No help for `{t}`.\n");
    }
    println!(
        "asale {VERSION} — control the Asale client service

USAGE
  asale <command> [options]

SERVICE
  start                Start the service in the background, then print its URL
  stop                 Stop the service
  restart              Stop and start it again
  status               Is it running, what is it selling, is anything stopping it
  reset-client-id      Generate a new client ID and device signing key
  logs [-f] [-n N]     Show (or follow) the service log

ACCESS
  open                 Open the app in a browser (starts the service if needed)
  url                  Print the app URL, including the access token
  expose on | off      Allow (or stop allowing) access from other machines —
                       applies immediately and survives reboots. `asale help expose`
  expose status        Who can reach the service right now
  desktop              Launch the Asale desktop app, if it is installed

SYSTEM
  autostart enable     Start the service when the machine boots
  autostart disable    Undo that
  autostart status     What is registered right now
  autoupdate enable    Authorize unattended system updates once
  autoupdate disable   Disable the system update task
  autoupdate status    Inspect the system update task
  update               Re-run the online installer to get the latest version
  uninstall [--purge]  Remove the service (--purge also deletes your data)

OPTIONS
  -b, --bind <ip:port> Address to listen on (default {default})
  -p, --port <n>       Just change the port
  -H, --host <ip>      expose only: bind one interface (e.g. a VPN address)
      --host <name>    url/open only: build the URL with this hostname
      --web            Listen on every interface, for browser access from
                       another machine. Requires the token; see `asale help web`
  -f, --foreground     start only: run in this terminal instead of detaching
      --json           status only: machine-readable output
  -h, --help [cmd]     This text, or help for one command
  -V, --version        Version

ENVIRONMENT
  ASALE_BIND           Default bind address
  ASALE_DATA_DIR       Where asale keeps its data (default ~/.asale)
  ASALED_BIN           Path to the asaled binary, if it is not on PATH

  On a machine with no desktop, this CLI is the whole client: start the service,
  open the printed URL from any browser. `asale help web` explains that mode.",
        default = paths::DEFAULT_BIND
    );
}

fn help_topic(topic: &str) -> Option<&'static str> {
    Some(match topic {
        "web" | "remote" | "headless" => {
            "asale help web — using Asale from a browser

  Asale's whole app is served by the local service, so a machine with no desktop
  is not a limitation: put the service on a port and use it from any browser.

    asale expose on               allow access from other machines, for good
    asale expose on --port 8080   and move it to another port
    asale start --web             the same thing for one launch only
    asale url                     print the URL, token included
    asale autostart enable        come back automatically after a reboot

  The token in that URL is the entire authorization: without it a browser gets
  the service's unlock page and none of the app. A browser that presents it is
  remembered for a day, after which it asks again — so keep the URL, or the
  token, somewhere you can get back to.

  Anyone who has that token can read your credentials and spend your balance, so:

    - keep the port closed to the internet (firewall, or bind to a VPN address
      with `--bind 10.0.0.5:9700`),
    - if it must be public, put a reverse proxy with TLS in front of it — the
      token travels in the URL, and plain HTTP hands it to the network,
    - the token is in ~/.asale/daemon.token; delete that file and restart the
      service to invalidate every URL you have shared."
        }
        "expose" | "public" | "access" => {
            "asale expose <on | off | status> [--port n] [--host ip]

  Who is allowed to reach the web UI. Unlike `asale start --web`, this is a
  setting shared by the CLI, desktop app, and boot service. The CLI restarts a
  daemon it manages to apply the change. If the desktop app runs the daemon,
  quit it from the tray icon and reopen it to apply the saved setting.

    asale expose on               every interface, port unchanged
    asale expose on --port 8080   and move it
    asale expose on --host <ip>   one interface only; a public address needs --i-know
                                  (plain HTTP — prefer a VPN address, an SSH tunnel,
                                  or a TLS reverse proxy)
    asale expose on --host 10.0.0.5   one interface only — a VPN address
    asale expose off              back to 127.0.0.1
    asale expose status           where it listens and who can get there

  `on` starts the service if it is stopped, since being reachable is the point.
  `off` does not — it only narrows what an already-running service accepts.

  Being reachable is not the same as being reached: the host firewall and, on a
  cloud VM, the provider's security group still have to allow the port. The
  public address of such a machine lives on the provider's NAT and cannot be
  read from inside it, so build that URL with `asale url --host <public-ip>`.

  What this does *not* do is add a second lock. The token is still the entire
  authorization — read `asale help web` before pointing this at the internet."
        }
        "start" => {
            "asale start [--bind ip:port | --port n | --web] [--foreground]

  Starts asaled in the background, waits for it to answer, then prints the URL.
  Already running: says so and prints the URL, so it is safe to run twice.

  The address is remembered in ~/.asale/asaled.bind, so a later `asale start`
  or `asale restart` keeps whatever mode you chose.

  --foreground runs it in this terminal instead — what a container entrypoint
  wants, and the fastest way to read a startup failure."
        }
        "stop" => {
            "asale stop

  Stops the service this CLI started, giving it ten seconds to close its market
  session cleanly before insisting.

  If the port answers but nothing was started here, it is the desktop app: it
  runs the same daemon inside itself. Quit it from the tray icon."
        }
        "reset-client-id" => {
            "asale reset-client-id [--bind ip:port | --port n]

  Give this running client a new device ID and signing key after restoring a
  backup on another machine. Your sign-in and configured accounts are kept.
  Active publishing disconnects and is scheduled to reconnect as a new device.
  The platform keeps the old device record and its device-specific history."
        }
        "autostart" => {
            "asale autostart <enable | disable | status>

  Registers the *headless service* with the system:

    macOS    a LaunchAgent in ~/Library/LaunchAgents
    Linux    a systemd unit — --user normally, system-wide when run as root
             (also enables lingering, so it survives logging out)
    Windows  a Task Scheduler boot task for the current Windows account
             (administrator PowerShell and the account password are required)

  This is separate from the desktop app's \"launch at login\" switch, which
  starts the window. On a server you want this one; on a laptop you probably
  want that one."
        }
        "uninstall" => {
            "asale uninstall [--purge --yes]

  Stops the service, removes the autostart registration, and deletes the asale
  and asaled binaries.

  Your data — ~/.asale, holding the local database, the device identity and the
  encrypted credential store — is kept unless you add --purge --yes. The device
  identity is what your reputation on the market is attached to, so removing it
  means starting over as a new device.

  The desktop app is uninstalled the usual way for your system (drag Asale.app
  to the Trash, `apt remove asale`, or Add/Remove Programs)."
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C5: a `--host` that is not this machine's, its LAN's or a VPN's needs
    /// the explicit `--i-know`.
    #[test]
    fn only_private_hosts_are_exposed_without_a_second_look() {
        for h in ["127.0.0.1", "10.0.0.5", "192.168.1.9", "172.16.0.1", "169.254.1.1", "::1", "fd00::1", "[fd00::1]", "fe80::1"] {
            assert!(host_is_private(h), "{h}");
        }
        for h in ["0.0.0.0", "::", "8.8.8.8", "203.0.113.4", "2001:db8::1", "example.com", "172.32.0.1"] {
            assert!(!host_is_private(h), "{h}");
        }
    }

    #[test]
    fn expose_on_opens_every_interface_and_keeps_the_port() {
        assert_eq!(exposed_bind("127.0.0.1:9700", true, None, None), "0.0.0.0:9700");
        assert_eq!(exposed_bind("127.0.0.1:8080", true, None, None), "0.0.0.0:8080");
    }

    #[test]
    fn expose_off_returns_to_loopback() {
        assert_eq!(exposed_bind("0.0.0.0:9700", false, None, None), "127.0.0.1:9700");
        // An install moved to another port stays there: `off` narrows who can
        // reach it, it does not undo unrelated settings.
        assert_eq!(exposed_bind("0.0.0.0:8080", false, None, None), "127.0.0.1:8080");
    }

    #[test]
    fn port_and_host_override() {
        assert_eq!(exposed_bind("127.0.0.1:9700", true, Some(8080), None), "0.0.0.0:8080");
        assert_eq!(exposed_bind("127.0.0.1:9700", true, None, Some("10.0.0.5")), "10.0.0.5:9700");
        assert_eq!(exposed_bind("127.0.0.1:9700", true, Some(8080), Some("10.0.0.5")), "10.0.0.5:8080");
    }

    #[test]
    fn ipv6_keeps_its_brackets() {
        assert_eq!(exposed_bind("[::1]:9700", true, None, Some("::")), "[::]:9700");
        assert_eq!(exposed_bind("[::1]:9700", true, None, Some("[fd00::1]")), "[fd00::1]:9700");
    }

    // ── status: the two facts a headless install has no other way to learn ──

    #[test]
    fn nothing_is_said_about_a_standing_the_gateway_has_not_reported() {
        // The shape before the first supply declaration, and the shape an older
        // gateway leaves behind. Inventing a reassuring line from no data is how
        // a seller ends up trusting a screen that knows nothing.
        assert_eq!(reputation_line(&serde_json::Value::Null), None);
        assert_eq!(reputation_line(&serde_json::json!({})), None);
    }

    #[test]
    fn a_blocked_seller_is_told_it_is_earning_nothing_and_why() {
        let line = reputation_line(&serde_json::json!({"score": 526, "min_score": 600, "blocked": true}))
            .expect("a standing was reported");
        assert!(line.contains("526") && line.contains("600"), "both numbers: {line}");
        assert!(line.contains("nothing is routed here"), "the consequence: {line}");
    }

    #[test]
    fn a_deployment_with_no_floor_does_not_advertise_one() {
        // `min_score: 0` means this deployment does not gate on reputation.
        // "700 — above the matching floor of 0" reads like a setting to worry
        // about, and there is none.
        let line = reputation_line(&serde_json::json!({"score": 700, "min_score": 0, "blocked": false})).unwrap();
        assert_eq!(line, "700");
        let line = reputation_line(&serde_json::json!({"score": 700, "min_score": 600, "blocked": false})).unwrap();
        assert!(line.contains("600"), "a real floor is worth naming: {line}");
    }

    #[test]
    fn a_build_the_platform_still_trades_with_prints_nothing() {
        assert_eq!(upgrade_block(&serde_json::Value::Null), None);
        assert_eq!(upgrade_block(&serde_json::json!({})), None);
    }

    #[test]
    fn a_refused_build_gets_both_versions_and_the_command_that_fixes_it() {
        let b = upgrade_block(&serde_json::json!({"current": "0.2.3", "min": "0.3.0", "path": "sell"}))
            .expect("a refusal was recorded");
        assert!(b.contains("0.2.3") && b.contains("0.3.0"), "both versions: {b}");
        assert!(b.contains("asale update"), "a way out: {b}");
        assert!(b.contains("sell"), "which half stopped working: {b}");
    }

    #[test]
    fn a_refusal_that_names_no_floor_still_reads_as_a_sentence() {
        // What an older gateway's 426 leaves behind. The bug this guards is
        // "requires  or newer".
        let b = upgrade_block(&serde_json::json!({"current": "0.2.3", "min": "", "path": "buy"})).unwrap();
        assert!(!b.contains("requires"), "no dangling requirement: {b}");
        assert!(b.contains("0.2.3") && b.contains("asale update"), "{b}");
    }

    /// The whole point of the command: what it produces has to read back as
    /// reachable (or not) through the same predicate the rest of the CLI uses.
    #[test]
    fn the_result_agrees_with_is_remote() {
        assert!(service::is_remote(&exposed_bind("127.0.0.1:9700", true, None, None)));
        assert!(service::is_remote(&exposed_bind("127.0.0.1:9700", true, None, Some("10.0.0.5"))));
        assert!(!service::is_remote(&exposed_bind("0.0.0.0:9700", false, None, None)));
        assert!(!service::is_remote(&exposed_bind("[::]:9700", false, None, None)));
    }
}
