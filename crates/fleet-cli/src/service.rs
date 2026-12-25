use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

pub const LAUNCHD_LABEL: &str = "sh.fleet.daemon";
pub const SYSTEMD_UNIT: &str = "fleetd.service";
pub const LINUX_PATH: &str = "%h/.local/bin:/usr/local/bin:/usr/bin:/bin";

/// Build the default macOS `PATH` for the launchd service environment.
pub fn macos_path(home: &Path) -> String {
    format!(
        "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
        home.display()
    )
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn systemd_quote_arg(arg: &str) -> String {
    if arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
    {
        let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        arg.to_string()
    }
}

/// Render a macOS LaunchAgent plist for `fleet daemon`.
pub fn render_launchd_plist(
    exe: &Path,
    data_dir: &Path,
    agents_dir: &Path,
    as_host: Option<&str>,
    home: &Path,
    out_log: &Path,
    err_log: &Path,
) -> String {
    let mut args = vec![
        exe.display().to_string(),
        "daemon".to_string(),
        "--data-dir".to_string(),
        data_dir.display().to_string(),
        "--agents-dir".to_string(),
        agents_dir.display().to_string(),
    ];
    if let Some(host) = as_host.map(str::trim).filter(|h| !h.is_empty()) {
        args.push("--as".to_string());
        args.push(host.to_string());
    }

    let mut prog_args = String::new();
    for arg in &args {
        prog_args.push_str("        <string>");
        prog_args.push_str(&xml_escape(arg));
        prog_args.push_str("</string>\n");
    }

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{prog_args}    </array>
    <key>KeepAlive</key>
    <true/>
    <key>RunAtLoad</key>
    <true/>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path}</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{out_log}</string>
    <key>StandardErrorPath</key>
    <string>{err_log}</string>
</dict>
</plist>
"#,
        label = xml_escape(LAUNCHD_LABEL),
        prog_args = prog_args,
        path = xml_escape(&macos_path(home)),
        out_log = xml_escape(&out_log.display().to_string()),
        err_log = xml_escape(&err_log.display().to_string()),
    )
}

/// Render a Linux systemd unit file for `fleet daemon`.
pub fn render_systemd_unit(
    exe: &Path,
    data_dir: &Path,
    agents_dir: &Path,
    as_host: Option<&str>,
    is_root: bool,
) -> String {
    let mut args = vec![
        exe.display().to_string(),
        "daemon".to_string(),
        "--data-dir".to_string(),
        data_dir.display().to_string(),
        "--agents-dir".to_string(),
        agents_dir.display().to_string(),
    ];
    if let Some(host) = as_host.map(str::trim).filter(|h| !h.is_empty()) {
        args.push("--as".to_string());
        args.push(host.to_string());
    }
    let exec_start = args
        .iter()
        .map(|a| systemd_quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let (home_env, user_line, wanted_by) = if is_root {
        ("/root", "User=root\n", "multi-user.target")
    } else {
        ("%h", "", "default.target")
    };

    format!(
        r#"[Unit]
Description=Fleet P2P daemon
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
{user_line}ExecStart={exec_start}
Restart=always
RestartSec=3
Environment="HOME={home_env}"
Environment="PATH={path}"

[Install]
WantedBy={wanted_by}
"#,
        user_line = user_line,
        exec_start = exec_start,
        home_env = home_env,
        path = LINUX_PATH,
        wanted_by = wanted_by,
    )
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .context("HOME environment variable is not set")
}

fn current_uid() -> Result<String> {
    let out = Command::new("id")
        .arg("-u")
        .output()
        .context("run `id -u`")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("`id -u` failed: {stderr}");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run_cmd(program: &str, args: &[&str]) -> Result<()> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("run {program} {}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!("{program} {} failed: {detail}", args.join(" "));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn launchd_plist_path() -> Result<PathBuf> {
    Ok(home_dir()?
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist")))
}

#[cfg(target_os = "linux")]
fn systemd_unit_path(is_root: bool) -> Result<PathBuf> {
    if is_root {
        Ok(PathBuf::from("/etc/systemd/system").join(SYSTEMD_UNIT))
    } else {
        Ok(home_dir()?
            .join(".config")
            .join("systemd")
            .join("user")
            .join(SYSTEMD_UNIT))
    }
}

/// Install and start the platform service (`LaunchAgent` on macOS, `systemd` on Linux).
pub fn install_service(data_dir: &Path, agents_dir: &Path, as_host: Option<&str>) -> Result<()> {
    let exe = std::env::current_exe().context("resolve current executable path")?;

    if cfg!(target_os = "macos") {
        #[cfg(target_os = "macos")]
        {
            let home = home_dir()?;
            let plist_path = launchd_plist_path()?;
            let logs_dir = home.join("Library").join("Logs");
            if let Some(parent) = plist_path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create {}", parent.display()))?;
            }
            std::fs::create_dir_all(&logs_dir)
                .with_context(|| format!("create {}", logs_dir.display()))?;

            let out_log = logs_dir.join("fleetd.out.log");
            let err_log = logs_dir.join("fleetd.err.log");
            let plist = render_launchd_plist(&exe, data_dir, agents_dir, as_host, &home, &out_log, &err_log);
            std::fs::write(&plist_path, plist)
                .with_context(|| format!("write {}", plist_path.display()))?;

            let uid = current_uid()?;
            let domain = format!("gui/{uid}");
            let target = format!("{domain}/{LAUNCHD_LABEL}");
            let plist_str = plist_path.to_string_lossy().to_string();

            let _ = Command::new("launchctl")
                .args(["bootout", &target])
                .output();
            run_cmd("launchctl", &["bootstrap", &domain, &plist_str])?;
            run_cmd("launchctl", &["kickstart", "-k", &target])?;
            return Ok(());
        }
    }

    if cfg!(target_os = "linux") {
        #[cfg(target_os = "linux")]
        {
            let is_root = current_uid()? == "0";
            let unit_path = systemd_unit_path(is_root)?;
            if let Some(parent) = unit_path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create {}", parent.display()))?;
            }
            let unit = render_systemd_unit(&exe, data_dir, agents_dir, as_host, is_root);
            std::fs::write(&unit_path, unit)
                .with_context(|| format!("write {}", unit_path.display()))?;

            if is_root {
                run_cmd("systemctl", &["daemon-reload"])?;
                run_cmd("systemctl", &["enable", "--now", "fleetd"])?;
            } else {
                run_cmd("systemctl", &["--user", "daemon-reload"])?;
                run_cmd("systemctl", &["--user", "enable", "--now", "fleetd"])?;
            }
            return Ok(());
        }
    }

    let _ = (exe, data_dir, agents_dir, as_host);
    bail!("unsupported operating system for service installation")
}

/// Stop and remove the platform service.
pub fn uninstall_service() -> Result<()> {
    if cfg!(target_os = "macos") {
        #[cfg(target_os = "macos")]
        {
            let uid = current_uid()?;
            let target = format!("gui/{uid}/{LAUNCHD_LABEL}");
            let _ = Command::new("launchctl")
                .args(["bootout", &target])
                .output();
            let plist_path = launchd_plist_path()?;
            if plist_path.exists() {
                std::fs::remove_file(&plist_path)
                    .with_context(|| format!("remove {}", plist_path.display()))?;
            }
            return Ok(());
        }
    }

    if cfg!(target_os = "linux") {
        #[cfg(target_os = "linux")]
        {
            let is_root = current_uid()? == "0";
            if is_root {
                let _ = Command::new("systemctl")
                    .args(["disable", "--now", "fleetd"])
                    .output();
            } else {
                let _ = Command::new("systemctl")
                    .args(["--user", "disable", "--now", "fleetd"])
                    .output();
            }
            let unit_path = systemd_unit_path(is_root)?;
            if unit_path.exists() {
                std::fs::remove_file(&unit_path)
                    .with_context(|| format!("remove {}", unit_path.display()))?;
            }
            if is_root {
                run_cmd("systemctl", &["daemon-reload"])?;
            } else {
                run_cmd("systemctl", &["--user", "daemon-reload"])?;
            }
            return Ok(());
        }
    }

    bail!("unsupported operating system for service removal")
}

/// Return a human-readable status string for the platform service.
pub fn service_status() -> Result<String> {
    if cfg!(target_os = "macos") {
        #[cfg(target_os = "macos")]
        {
            let uid = current_uid()?;
            let target = format!("gui/{uid}/{LAUNCHD_LABEL}");
            let out = Command::new("launchctl")
                .args(["print", &target])
                .output()
                .context("run launchctl print")?;
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if out.status.success() {
                return Ok(stdout);
            }
            let plist_path = launchd_plist_path()?;
            if plist_path.exists() {
                return Ok(format!(
                    "not loaded (plist present at {}): {stderr}",
                    plist_path.display()
                ));
            }
            return Ok(format!("not installed ({})", plist_path.display()));
        }
    }

    if cfg!(target_os = "linux") {
        #[cfg(target_os = "linux")]
        {
            let is_root = current_uid()? == "0";
            let args: &[&str] = if is_root {
                &["status", "fleetd", "--no-pager"]
            } else {
                &["--user", "status", "fleetd", "--no-pager"]
            };
            let out = Command::new("systemctl")
                .args(args)
                .output()
                .context("run systemctl status")?;
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if !stdout.is_empty() {
                return Ok(stdout);
            }
            if !stderr.is_empty() {
                return Ok(stderr);
            }
            return Ok(format!("systemctl exited with status {}", out.status));
        }
    }

    bail!("unsupported operating system for service status")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchd_plist_contains_required_keys_and_paths() {
        let home = Path::new("/Users/alice");
        let plist = render_launchd_plist(
            Path::new("/usr/local/bin/fleet"),
            Path::new("/Users/alice/.local/share/fleet"),
            Path::new("/Users/alice/.agents"),
            None,
            home,
            Path::new("/Users/alice/Library/Logs/fleetd.out.log"),
            Path::new("/Users/alice/Library/Logs/fleetd.err.log"),
        );

        let expected_path = macos_path(home);
        assert!(plist.starts_with(r#"<?xml version="1.0" encoding="UTF-8"?>"#));
        assert!(plist.contains("<plist version=\"1.0\">"));
        assert!(plist.contains("<key>Label</key>\n    <string>sh.fleet.daemon</string>"));
        assert!(plist.contains("<string>/usr/local/bin/fleet</string>"));
        assert!(plist.contains("<string>daemon</string>"));
        assert!(plist.contains("<string>--data-dir</string>"));
        assert!(plist.contains("<string>/Users/alice/.local/share/fleet</string>"));
        assert!(plist.contains("<string>--agents-dir</string>"));
        assert!(plist.contains("<string>/Users/alice/.agents</string>"));
        assert!(!plist.contains("<string>--as</string>"));
        assert!(plist.contains("<key>KeepAlive</key>\n    <true/>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains(&format!("<string>{expected_path}</string>")));
        assert!(plist.contains("<string>/Users/alice/Library/Logs/fleetd.out.log</string>"));
        assert!(plist.contains("<string>/Users/alice/Library/Logs/fleetd.err.log</string>"));
    }

    #[test]
    fn launchd_plist_includes_as_host_and_escapes_xml() {
        let plist = render_launchd_plist(
            Path::new("/opt/bin/fleet & co"),
            Path::new("/tmp/data"),
            Path::new("/tmp/agents"),
            Some("node-a"),
            Path::new("/Users/alice"),
            Path::new("/tmp/out.log"),
            Path::new("/tmp/err.log"),
        );

        assert!(plist.contains("<string>/opt/bin/fleet &amp; co</string>"));
        assert!(plist.contains("<string>--as</string>"));
        assert!(plist.contains("<string>node-a</string>"));
    }

    #[test]
    fn systemd_unit_user_mode_has_expected_directives() {
        let unit = render_systemd_unit(
            Path::new("/home/user/.local/bin/fleet"),
            Path::new("/home/user/.local/share/fleet"),
            Path::new("/home/user/.agents"),
            None,
            false,
        );

        assert!(unit.contains("[Unit]"));
        assert!(unit.contains("[Service]"));
        assert!(unit.contains("[Install]"));
        assert!(unit.contains(
            "ExecStart=/home/user/.local/bin/fleet daemon --data-dir /home/user/.local/share/fleet --agents-dir /home/user/.agents"
        ));
        assert!(unit.contains("Restart=always"));
        assert!(unit.contains("RestartSec=3"));
        assert!(unit.contains(r#"Environment="HOME=%h""#));
        assert!(!unit.contains("User=root"));
        assert!(unit.contains(r#"Environment="PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin""#));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn systemd_unit_root_mode_includes_as_host_and_quotes_spaces() {
        let unit = render_systemd_unit(
            Path::new("/usr/local/bin/fleet"),
            Path::new("/var/lib/fleet data"),
            Path::new("/root/.agents"),
            Some("node-b"),
            true,
        );

        assert!(unit.contains("User=root"));
        assert!(unit.contains(r#"Environment="HOME=/root""#));
        assert!(unit.contains(r#"Environment="PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin""#));
        assert!(unit.contains(
            r#"ExecStart=/usr/local/bin/fleet daemon --data-dir "/var/lib/fleet data" --agents-dir /root/.agents --as node-b"#
        ));
        assert!(unit.contains("WantedBy=multi-user.target"));
    }
}
