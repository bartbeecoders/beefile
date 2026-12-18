//! MEGA only through the Mullvad VPN. With the option on, BeeFile connects
//! Mullvad when it is not connected yet, binds every MEGA socket to the
//! tunnel interface (SO_BINDTODEVICE), and asks before each request whether
//! the tunnel is still there. While it is gone, nothing is sent to MEGA,
//! not even a DNS lookup: requests fail with a message instead of leaking
//! past the VPN.
//!
//! Mullvad's Linux app has no way to send one program's traffic through the
//! tunnel and leave the rest outside (its split tunneling only excludes), so
//! a connected Mullvad carries the whole computer's traffic. BeeFile never
//! disconnects it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long `mullvad connect` may take before BeeFile gives up.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

pub const NOT_CONNECTED: &str =
    "Mullvad VPN is not connected, so BeeFile sends nothing to MEGA. Connect Mullvad, \
     or turn off \"MEGA only through Mullvad VPN\" in the MEGA menu.";

/// `~/.config/beefile/mega-vpn`: holds `mullvad` while the option is on. A
/// file, so the MCP server follows the window.
fn setting_file() -> PathBuf {
    crate::fsops::config_dir().join("mega-vpn")
}

pub fn enabled() -> bool {
    std::fs::read_to_string(setting_file()).is_ok_and(|text| text.trim() == "mullvad")
}

pub fn set_enabled(on: bool) -> Result<(), String> {
    let path = setting_file();
    if !on {
        return match std::fs::remove_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.to_string()),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(crate::fsops::config_dir()).map_err(|err| err.to_string())?;
    std::fs::write(&path, "mullvad\n").map_err(|err| err.to_string())
}

pub fn installed() -> bool {
    Command::new("mullvad")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Mullvad's tunnel state: `connected`, `connecting`, `disconnected`, `error`…
pub fn state() -> Option<String> {
    let out = Command::new("mullvad")
        .args(["status", "--json"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    json.get("state")?.as_str().map(str::to_string)
}

/// The tunnel's network interface (`wg0-mullvad`), while it exists.
pub fn interface() -> Option<String> {
    tunnel_in(Path::new("/sys/class/net"))
}

fn tunnel_in(dir: &Path) -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("mullvad"))
        .collect();
    names.sort();
    names.into_iter().next()
}

/// Connect Mullvad when it is not, and return the tunnel interface.
/// Blocking: up to `CONNECT_TIMEOUT`.
pub fn ensure_connected() -> Result<String, String> {
    if state().as_deref() == Some("connected") {
        if let Some(name) = interface() {
            return Ok(name);
        }
    }
    if !installed() {
        return Err("MEGA is set to go through Mullvad VPN, but the mullvad command is not installed. \
                    Install Mullvad, or turn the option off in the MEGA menu."
            .into());
    }
    let mut child = Command::new("mullvad")
        .args(["connect", "--wait"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("mullvad connect: {err}"))?;
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "Mullvad did not connect within {} s. BeeFile sends nothing to MEGA until it does.",
                    CONNECT_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(err) => return Err(format!("mullvad connect: {err}")),
        }
    }
    match (state().as_deref(), interface()) {
        (Some("connected"), Some(name)) => Ok(name),
        (state, _) => {
            let mut detail = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                use std::io::Read;
                let _ = stderr.read_to_string(&mut detail);
            }
            let detail = detail.trim();
            Err(format!(
                "Mullvad could not connect (state: {}{}{}). BeeFile sends nothing to MEGA until it does.",
                state.unwrap_or("unknown"),
                if detail.is_empty() { "" } else { ", " },
                detail
            ))
        }
    }
}

/// Before each MEGA request: the tunnel interface the sockets are bound to
/// must still be there. Checking `/sys` costs no process.
pub fn gate(interface: String) -> mega::Gate {
    std::sync::Arc::new(move || {
        if Path::new("/sys/class/net").join(&interface).exists() {
            Ok(())
        } else {
            Err(NOT_CONNECTED.to_string())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_tunnel_interface() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(tunnel_in(dir.path()), None);
        for name in ["lo", "eno1", "wg0-mullvad"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        assert_eq!(tunnel_in(dir.path()).as_deref(), Some("wg0-mullvad"));
    }
}
