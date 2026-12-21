//! Local shell only. Never accept an executable, PID or command from the webview.
use std::process::Command;

fn cli(tool: &str) -> Option<&'static str> {
    Some(match tool {
        "codex" => "codex",
        "claude" => "claude",
        "gemini" => "gemini",
        "antigravity" => "agy",
        "openclaw" => "openclaw",
        "hermes" => "hermes",
        "opencode" => "opencode",
        "dsh" => "dsh",
        _ => return None,
    })
}

#[cfg(target_os = "macos")]
fn desktop(target: &str, action: &str) -> Result<bool, String> {
    let name = match target {
        "chatgpt" => "ChatGPT",
        "codex-desktop" => "Codex",
        "claude-desktop" => "Claude",
        _ => return Err("Unknown app".into()),
    };
    let path = asale_daemon::tool_config::desktop_bundle(name).ok_or("App not installed")?;
    // NSRunningApplication.terminate requests a normal quit. Respect cancellation
    // and unsaved work, and never relaunch over a process that has not exited.
    let script = r#"function run(args) {
        ObjC.import('AppKit');
        function active() {
            return $.NSWorkspace.sharedWorkspace.runningApplications.js.filter(
                a => ObjC.unwrap(a.bundleURL.path) === args[0]);
        }
        const apps = active();
        if (args[1] === 'status') return apps.length ? 'running' : 'idle';
        if (apps.length && args[1] !== 'restart') throw Error('Already running');
        apps.forEach(a => { a.terminate; });
        for (let i = 0; i < 100 && active().length; i++) delay(0.1);
        if (active().length) throw Error('App still running');
        return 'idle';
    }"#;
    let result = Command::new("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", script])
        .arg(&path)
        .arg(action)
        .output()
        .map_err(|e| e.to_string())?;
    if !result.status.success() {
        return Err(String::from_utf8_lossy(&result.stderr).into_owned());
    }
    if action == "status" {
        return Ok(result.stdout.starts_with(b"running"));
    }
    let status = Command::new("/usr/bin/open")
        .arg(path)
        .status()
        .map_err(|e| e.to_string())?;
    status
        .success()
        .then_some(true)
        .ok_or_else(|| "Cannot open app".into())
}

fn terminal(bin: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            r#"tell application "Terminal"
            do script "cd ~ && {bin}"
            activate
        end tell"#
        );
        let out = Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        Command::new("cmd.exe")
            .args(["/d", "/k", bin])
            .creation_flags(0x10)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let mut child = Command::new("x-terminal-emulator")
            .args(["-e", bin])
            .spawn()
            .map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

#[tauri::command]
pub async fn buy_launch(target: String, action: String) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || {
        if let Some(bin) = cli(&target) {
            if action != "start" {
                return Err("CLI sessions cannot be restarted".into());
            }
            return terminal(bin).map(|_| true);
        }
        #[cfg(target_os = "macos")]
        if matches!(action.as_str(), "status" | "start" | "restart") {
            return desktop(&target, &action);
        }
        Err("Unsupported target".into())
    })
    .await
    .map_err(|e| e.to_string())?
}
