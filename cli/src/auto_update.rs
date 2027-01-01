//! One-time registration of a privileged updater, rather than prompting after
//! every desktop exit. The job runs a protected copy of asaled, not a script or
//! executable writable by an unprivileged account.
use crate::paths;
use anyhow::{bail, Context, Result};
use std::path::PathBuf;
#[cfg(any(target_os = "linux", windows))]
use std::{path::Path, process::Command};

// WScript is a GUI executable, so the scheduler does not allocate a console
// for the task. Run waits for PowerShell and returns its exit code.
#[cfg(windows)]
const WINDOWS_UPDATE_LAUNCHER: &str = r#"
var shell = new ActiveXObject("WScript.Shell");
var files = new ActiveXObject("Scripting.FileSystemObject");
shell.CurrentDirectory = files.GetParentFolderName(WScript.ScriptFullName);
var system = files.GetParentFolderName(WScript.FullName);
var command = '"' + system + '\\WindowsPowerShell\\v1.0\\powershell.exe"' +
    ' -NoProfile -NonInteractive -ExecutionPolicy Bypass -File update.ps1';
WScript.Quit(shell.Run(command, 0, true));
"#;

fn call(command: &str, body: serde_json::Value) -> Result<serde_json::Value> {
    let addr = crate::http::dial_addr(&crate::service::resolve_bind(None));
    anyhow::ensure!(
        addr.ip().is_loopback() || std::net::TcpListener::bind((addr.ip(), 0)).is_ok(),
        "Run this on the machine hosting asaled"
    );
    let token = paths::read_token().context(
        "Start asaled first. Set ASALE_AUTO_UPDATE=off to disable updates before startup.",
    )?;
    let reply =
        crate::http::call(addr, command, &token, &body).context("Local daemon unavailable")?;
    let value = reply.json().context("Invalid daemon response")?;
    anyhow::ensure!(
        reply.status == 200,
        "{}",
        value["message"]
            .as_str()
            .unwrap_or("Update the local daemon first")
    );
    Ok(value)
}

pub fn component(args: &[&str]) -> Result<u8> {
    use std::io::{IsTerminal, Write};
    match args.first().copied().unwrap_or("status") {
        "status" => println!("{}", call("update_policy", serde_json::json!({}))?["cloak"]),
        "accept" => {
            println!("While selling, Asale can load and independently update the signed, closed-source Cloak module. It processes Claude requests and certification evidence. Official builds default to automatic program updates while selling. See https://asale.ai/zh/announcements");
            if !args.contains(&"--yes") {
                anyhow::ensure!(
                    std::io::stdin().is_terminal(),
                    "Read the notice and pass --yes to accept"
                );
                print!("Accept? [y/N] ");
                std::io::stdout().flush()?;
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !answer.trim().eq_ignore_ascii_case("y") {
                    return Ok(1);
                }
            }
            call("accept_seller_component", serde_json::json!({}))?;
            println!("Accepted. No sales enabled.");
        }
        _ => bail!("use asale cloak status|accept"),
    }
    Ok(0)
}

pub fn configure(args: &[&str]) -> Result<u8> {
    let action = args.first().copied().unwrap_or("status");
    let registration = args
        .iter()
        .any(|a| matches!(*a, "--system" | "--system-package" | "--desktop-target"));
    if registration {
        return system_job(args);
    }
    let mode = match action {
        "enable" => "auto",
        "disable" => "off",
        "notify" | "default" | "status" => action,
        _ => bail!("use asale autoupdate enable|disable|notify|default|status"),
    };
    let result = if mode == "status" {
        call("update_policy", serde_json::json!({}))
    } else {
        call("set_update_mode", serde_json::json!({"mode":mode}))
    };
    if let Ok(policy) = &result {
        println!(
            "updates: {} (preference: {}, selling: {}, official: {})",
            policy["mode"], policy["preference"], policy["selling"], policy["official"]
        );
    }
    #[cfg(any(target_os = "linux", windows))]
    if matches!(action, "status" | "disable") {
        #[cfg(target_os = "linux")]
        let installed = Path::new("/etc/systemd/system/asale-update.timer").is_file();
        #[cfg(windows)]
        let installed = Command::new("schtasks.exe")
            .args(["/Query", "/TN", "AsaleAutomaticUpdate"])
            .output()
            .is_ok_and(|o| o.status.success());
        if installed {
            system_job(args)?;
        } else {
            println!("system update job: not installed");
        }
    }
    result?;
    Ok(0)
}

fn system_job(args: &[&str]) -> Result<u8> {
    let action = args.first().copied().unwrap_or("status");
    let value = |key: &str| args.windows(2).find(|p| p[0] == key).map(|p| p[1]);
    let data = value("--data-dir")
        .map(PathBuf::from)
        .unwrap_or_else(paths::data_dir);
    #[cfg(not(windows))]
    let package = args.contains(&"--system-package");
    let source = paths::find_asaled().context("install the matching daemon first")?;
    let prefix = source.parent().context("invalid daemon path")?;
    #[cfg(target_os = "linux")]
    {
        if action == "status" {
            Command::new("systemctl")
                .args(["status", "asale-update.timer", "--no-pager"])
                .status()?;
            return Ok(0);
        }
        if action == "disable" {
            anyhow::ensure!(
                Command::new("systemctl")
                    .args(["disable", "--now", "asale-update.timer"])
                    .status()?
                    .success(),
                "administrator authorization is required once"
            );
            return Ok(0);
        }
        if action != "enable" {
            bail!("use asale autoupdate enable|disable|status");
        }
        anyhow::ensure!(
            Command::new("id").arg("-u").output()?.stdout == b"0\n",
            "run this setup once as administrator (sudo); ordinary updates will not prompt"
        );
        let directory = Path::new("/usr/local/lib/asale-updater");
        std::fs::create_dir_all(directory)?;
        std::fs::copy(&source, directory.join("asaled"))?;
        let esc = |s: &Path| -> Result<String> {
            let v = s.to_str().context("non-UTF8 path")?;
            anyhow::ensure!(!v.contains(['\n', '\r']), "invalid path");
            Ok(format!(
                "\"{}\"",
                v.replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('%', "%%")
            ))
        };
        let service=format!("[Unit]\nDescription=Asale unattended update supervisor\n[Service]\nType=oneshot\nExecStart=/usr/local/lib/asale-updater/asaled --signed-updates --update-once {}\nEnvironment={}\nEnvironment={}\nTimeoutStartSec=15min\n",if package {"--system-package"} else {""},esc(Path::new(&format!("ASALE_DATA_DIR={}",data.display())))?,esc(Path::new(&format!("ASALE_UPDATE_PREFIX={}",prefix.display())))?);
        std::fs::write("/etc/systemd/system/asale-update.service", service)?;
        std::fs::write("/etc/systemd/system/asale-update.timer","[Unit]\nDescription=Check Asale updates every ten minutes\n[Timer]\nOnBootSec=2min\nOnUnitInactiveSec=10min\nPersistent=true\n[Install]\nWantedBy=timers.target\n")?;
        anyhow::ensure!(
            Command::new("systemctl")
                .arg("daemon-reload")
                .status()?
                .success(),
            "could not reload systemd"
        );
        anyhow::ensure!(
            Command::new("systemctl")
                .args(["enable", "--now", "asale-update.timer"])
                .status()?
                .success(),
            "could not enable update timer"
        );
        println!("Unattended system updates enabled; administrator authorization will not be requested during updates.");
        return Ok(0);
    }
    #[cfg(windows)]
    {
        let task = "AsaleAutomaticUpdate";
        if action == "status" {
            Command::new("schtasks.exe")
                .args(["/Query", "/TN", task])
                .status()?;
            return Ok(0);
        }
        if action == "disable" {
            anyhow::ensure!(
                Command::new("schtasks.exe")
                    .args(["/Delete", "/TN", task, "/F"])
                    .status()?
                    .success(),
                "could not disable task"
            );
            return Ok(0);
        }
        if action != "enable" {
            bail!("use asale autoupdate enable|disable|status");
        }
        let program_files = PathBuf::from(std::env::var("ProgramFiles")?);
        let protected = program_files.join("AsaleUpdater");
        std::fs::create_dir_all(&protected)
            .context("run this one-time setup in an administrator terminal")?;
        std::fs::copy(&source, protected.join("asaled.exe"))?;
        let q = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', "''"));
        let desktop = value("--desktop-target").map(PathBuf::from);
        let body = format!(
            "$ErrorActionPreference = 'Stop'\n$env:ASALE_DATA_DIR = {}\n$env:ASALE_UPDATE_PREFIX = {}\n{}\n& {} --signed-updates --update-once\nexit $LASTEXITCODE\n",
            q(&data),
            q(prefix),
            desktop
                .as_ref()
                .map(|p| format!("$env:ASALE_UPDATE_DESKTOP={}", q(p)))
                .unwrap_or_default(),
            q(&protected.join("asaled.exe"))
        );
        // Windows PowerShell 5.1 needs a BOM to read UTF-8 paths in a script.
        std::fs::write(protected.join("update.ps1"), format!("\u{feff}{body}"))?;
        let launcher = protected.join("update-launcher.js");
        std::fs::write(&launcher, WINDOWS_UPDATE_LAUNCHER)?;
        // Install the task only after the protected worker and its configuration
        // exist. The current user's interactive token keeps GUI relaunches in
        // that user's session; /RL HIGHEST is authorized at setup time.
        let wscript = PathBuf::from(std::env::var_os("SystemRoot").context("missing SystemRoot")?)
            .join("System32")
            .join("wscript.exe");
        let command = format!(
            "\"{}\" //B //E:JScript \"{}\"",
            wscript.display(),
            launcher.display()
        );
        // /F also replaces the old console-launching task on a reinstall.
        anyhow::ensure!(
            Command::new("schtasks.exe")
                .args([
                    "/Create", "/TN", task, "/SC", "MINUTE", "/MO", "10", "/TR", &command, "/RL",
                    "HIGHEST", "/IT", "/F"
                ])
                .status()?
                .success(),
            "run setup once in an administrator terminal"
        );
        return Ok(0);
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (action, data, package, prefix);
        bail!("Privileged job registration is available on Linux and Windows");
    }
}
