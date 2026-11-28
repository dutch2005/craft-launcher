//! Privileged helper client.
//!
//! The launcher's UI never runs elevated. When a privileged helper (a Windows
//! service, a macOS privileged helper tool, or a Linux systemd unit) is installed,
//! installs/updates/uninstalls are delegated to it over authenticated IPC, so no
//! per-operation UAC/polkit prompt appears. When no helper is reachable, every
//! method here returns `None` and the caller keeps the existing prompted code path.
//!
//! This module only contains the *client* side and the shared request/response
//! vocabulary. The helper binary itself lives in a separate crate/binary and is
//! out of scope for this change.

use serde::{Deserialize, Serialize};

/// What the helper is asked to do. Validated against the catalog before acting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperRequest {
    /// Install or update `app` to `version` from `asset_url`, verifying `sha256`.
    Install {
        app: String,
        version: String,
        asset_url: String,
        sha256: Option<String>,
    },
    /// Remove `app`.
    Uninstall {
        app: String,
    },
    /// Replace the launcher itself and restart it.
    UpdateLauncher {
        version: String,
        asset_url: String,
        sha256: Option<String>,
    },
    /// Liveness/health check.
    Ping,
    /// Cancel an in-progress operation for `app`.
    Cancel {
        app: String,
    },
}

/// The helper's reply to a [`HelperRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperReply {
    /// The helper is alive and ready.
    Pong,
    /// The operation started; progress arrives as [`HelperProgress`] events.
    Started,
    /// The operation finished successfully.
    Finished { message: String },
    /// The operation failed.
    Failed { error: String },
}

/// A progress event streamed by the helper during a long operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperProgress {
    Downloading { done: u64, total: u64 },
    Reconnecting { done: u64, total: u64 },
    Verifying,
    Installing,
    Removing,
}

/// On-the-wire envelope for IPC between the launcher (client) and the helper (server).
/// Newline-delimited JSON over a TCP loopback connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Wire {
    Request(HelperRequest),
    Progress(HelperProgress),
    Reply(HelperReply),
    /// Shared auth token (optional in dev mode).
    Token(Option<String>),
}

/// Read the shared helper auth token, if any.
pub fn helper_token() -> Option<String> {
    if let Ok(t) = std::env::var("ARTCRAFT_HELPER_TOKEN") {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    #[cfg(windows)]
    {
        if let Some(pd) = std::env::var_os("PROGRAMDATA") {
            let p = std::path::PathBuf::from(pd).join("ArtCraft Launcher").join("helper.token");
            if let Ok(t) = std::fs::read_to_string(p) {
                let t = t.trim().to_string();
                if !t.is_empty() {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// Client handle for a reachable helper. `None` means "no helper: use the prompted path".
#[derive(Clone, Debug)]
pub struct HelperClient {
    /// TCP endpoint the helper listens on.
    pub endpoint: String,
}

const ENDPOINT: &str = "127.0.0.1:47414";

impl HelperClient {
    /// Probe for a helper on this machine. Returns `Some` only when the helper is
    /// installed **and** reachable. Uses a short TCP timeout.
    pub fn probe() -> Option<Self> {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpStream;
        use std::time::Duration;
        let mut stream = TcpStream::connect_timeout(
            &ENDPOINT.parse().ok()?,
            Duration::from_millis(300),
        )
        .ok()?;
        stream.set_read_timeout(Some(Duration::from_millis(500))).ok()?;
        stream.set_write_timeout(Some(Duration::from_millis(500))).ok()?;
        let tok = Wire::Token(helper_token());
        let mut tline = serde_json::to_string(&tok).ok()?;
        tline.push('\n');
        stream.write_all(tline.as_bytes()).ok()?;
        let req = Wire::Request(HelperRequest::Ping);
        let mut line = serde_json::to_string(&req).ok()?;
        line.push('\n');
        stream.write_all(line.as_bytes()).ok()?;
        stream.flush().ok()?;
        let mut reader = BufReader::new(stream);
        let mut buf = String::new();
        reader.read_line(&mut buf).ok()?;
        let msg: Wire = serde_json::from_str(buf.trim()).ok()?;
        match msg {
            Wire::Reply(HelperReply::Pong) => Some(Self { endpoint: ENDPOINT.to_string() }),
            _ => None,
        }
    }

    /// Whether this client represents a live helper.
    pub fn is_live(&self) -> bool {
        Self::probe().is_some()
    }

    /// Ask the helper to install/update `app`. Progress is reported via `on_progress`.
    pub fn install(
        &self,
        app: &str,
        version: &str,
        asset_url: &str,
        sha256: Option<String>,
        mut on_progress: impl FnMut(HelperProgress),
    ) -> Result<String, String> {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpStream;
        use std::time::Duration;
        let mut stream = TcpStream::connect(&self.endpoint).map_err(|e| e.to_string())?;
        stream.set_read_timeout(Some(Duration::from_secs(300))).map_err(|e| e.to_string())?;
        let tok = Wire::Token(helper_token());
        let mut tline = serde_json::to_string(&tok).map_err(|e| e.to_string())?;
        tline.push('\n');
        stream.write_all(tline.as_bytes()).map_err(|e| e.to_string())?;
        let req = Wire::Request(HelperRequest::Install {
            app: app.to_string(),
            version: version.to_string(),
            asset_url: asset_url.to_string(),
            sha256,
        });
        let mut line = serde_json::to_string(&req).map_err(|e| e.to_string())?;
        line.push('\n');
        stream.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream);
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = reader.read_line(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("helper closed the connection".into());
            }
            let msg: Wire = serde_json::from_str(buf.trim()).map_err(|e| e.to_string())?;
            match msg {
                Wire::Progress(p) => on_progress(p),
                Wire::Reply(HelperReply::Finished { message }) => return Ok(message),
                Wire::Reply(HelperReply::Failed { error }) => return Err(error),
                _ => {}
            }
        }
    }

    /// Ask the helper to uninstall `app`.
    pub fn uninstall(&self, app: &str) -> Result<String, String> {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpStream;
        use std::time::Duration;
        let mut stream = TcpStream::connect(&self.endpoint).map_err(|e| e.to_string())?;
        stream.set_read_timeout(Some(Duration::from_secs(300))).map_err(|e| e.to_string())?;
        let tok = Wire::Token(helper_token());
        let mut tline = serde_json::to_string(&tok).map_err(|e| e.to_string())?;
        tline.push('\n');
        stream.write_all(tline.as_bytes()).map_err(|e| e.to_string())?;
        let req = Wire::Request(HelperRequest::Uninstall { app: app.to_string() });
        let mut line = serde_json::to_string(&req).map_err(|e| e.to_string())?;
        line.push('\n');
        stream.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream);
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = reader.read_line(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("helper closed the connection".into());
            }
            let msg: Wire = serde_json::from_str(buf.trim()).map_err(|e| e.to_string())?;
            match msg {
                Wire::Reply(HelperReply::Finished { message }) => return Ok(message),
                Wire::Reply(HelperReply::Failed { error }) => return Err(error),
                _ => {}
            }
        }
    }

    /// Ask the helper to cancel an in-progress operation for `app`.
    pub fn cancel(&self, app: &str) -> Result<(), String> {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpStream;
        use std::time::Duration;
        let mut stream = TcpStream::connect(&self.endpoint).map_err(|e| e.to_string())?;
        stream.set_read_timeout(Some(Duration::from_secs(30))).map_err(|e| e.to_string())?;
        let tok = Wire::Token(helper_token());
        let mut tline = serde_json::to_string(&tok).map_err(|e| e.to_string())?;
        tline.push('\n');
        stream.write_all(tline.as_bytes()).map_err(|e| e.to_string())?;
        let req = Wire::Request(HelperRequest::Cancel { app: app.to_string() });
        let mut line = serde_json::to_string(&req).map_err(|e| e.to_string())?;
        line.push('\n');
        stream.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream);
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = reader.read_line(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("helper closed the connection".into());
            }
            let msg: Wire = serde_json::from_str(buf.trim()).map_err(|e| e.to_string())?;
            match msg {
                Wire::Reply(HelperReply::Finished { .. }) => return Ok(()),
                Wire::Reply(HelperReply::Failed { error }) => return Err(error),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_helper_is_reachable_today() {
        // The helper binary does not exist yet, so probing must not claim one is there.
        assert!(HelperClient::probe().is_none());
    }

    #[test]
    fn request_round_trips_through_serde() {
        let req = HelperRequest::Install {
            app: "photocraft".into(),
            version: "1.2.3".into(),
            asset_url: "https://example.com/x.msi".into(),
            sha256: Some("abc".into()),
        };
        let json = serde_json::to_string(&req).expect("serialize");
        let back: HelperRequest = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(req, back);
    }

    #[test]
    fn ping_reply_round_trips_through_serde() {
        let reply = HelperReply::Pong;
        let json = serde_json::to_string(&reply).expect("serialize");
        let back: HelperReply = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(reply, back);
    }
}