//! `--browser=host`: Pi drives a dedicated Chrome on the Mac.
//!
//! Chrome talks CDP only over a pipe Pithos holds (`chrome`). Pi's client
//! reaches a token-gated loopback bridge (`bridge`), which relays one client at
//! a time (`relay`) and refuses anything that would reach past the pages Pi
//! opened into the Mac itself (`policy`).
mod bridge;
mod chrome;
pub mod policy;
mod relay;

use std::{
    io,
    path::{Path, PathBuf},
};

pub struct HostBrowser {
    // Field order is drop order: close Chrome before releasing its profile.
    bridge: bridge::Bridge,
    profile: chrome::HostProfile,
}

impl std::fmt::Debug for HostBrowser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostBrowser([redacted])")
    }
}

impl HostBrowser {
    /// Lock the profile under `state`, start the bridge and open Chrome.
    /// `proxy_port` is the run gateway's loopback port; `log` takes Chrome's stderr.
    pub fn start(home: &Path, state: &Path, proxy_port: u16, log: PathBuf) -> io::Result<Self> {
        let profile = chrome::HostProfile::acquire(state)?;
        let launcher = chrome::ChromeLauncher {
            binary: chrome::find_chrome(home)?,
            profile: profile.profile().to_owned(),
            proxy_port,
            log,
        };
        let mut token = [0; 32];
        getrandom::fill(&mut token).map_err(io::Error::other)?;
        let token = token.iter().map(|b| format!("{b:02x}")).collect();
        let bridge = bridge::Bridge::start(Box::new(launcher), token)?;
        bridge.ensure_chrome()?;
        Ok(Self { bridge, profile })
    }

    /// The bridge's Mac loopback port, reached from Pi's container.
    pub fn bridge_port(&self) -> u16 {
        self.bridge.port()
    }

    pub fn profile(&self) -> &Path {
        self.profile.profile()
    }

    /// Pi's connection file. The token admits one client to this run's
    /// bridge; it is not a Chrome or website credential.
    pub fn client_config(&self) -> serde_json::Value {
        serde_json::json!({
            "mode": "host",
            "endpoint": format!("ws://host.docker.internal:{}{}", self.bridge.port(), bridge::PATH),
            "token": self.bridge.token(),
        })
    }
}
