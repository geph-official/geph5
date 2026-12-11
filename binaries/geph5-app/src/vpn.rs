//! Uniform VPN controller and the single VPN platform-selection point.

use std::net::IpAddr;

use crate::platform::{ChildTransport, PacketMode};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(target_os = "macos")]
use macos as backend;
#[cfg(target_os = "windows")]
use windows as backend;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
compile_error!("geph5-app supports only Linux, macOS, and Windows");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum NetworkAction {
    Healthy,
    Reconcile,
}

pub(crate) struct NetworkProbe {
    generation: u64,
    snapshot: backend::NetworkSnapshot,
}

pub(crate) struct CheckedNetwork {
    pub generation: u64,
    pub action: NetworkAction,
}

/// All live VPN state. Teardown is explicit; setup rollback is handled inside
/// each backend.
pub(crate) struct Vpn {
    handle: Option<backend::VpnHandle>,
    generation: u64,
    #[cfg(target_os = "windows")]
    pump: Option<backend::Pump>,
}

impl Vpn {
    pub(crate) fn new() -> Self {
        Self {
            handle: None,
            generation: 0,
            #[cfg(target_os = "windows")]
            pump: None,
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Ensure a live VPN backend exists and reassert its complete externally
    /// visible state. An existing backend is never torn down here.
    pub(crate) fn ensure_active(
        &mut self,
        allow_lan: bool,
        service_user: Option<(u32, u32)>,
    ) -> anyhow::Result<()> {
        if let Some(handle) = self.handle.as_mut() {
            backend::reconcile(handle, allow_lan, service_user)?;
        } else {
            self.handle = Some(backend::setup(allow_lan, service_user)?);
        }
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    pub(crate) fn packet_mode(&self, want_vpn: bool) -> PacketMode {
        if !want_vpn {
            return PacketMode::None;
        }
        self.handle
            .as_ref()
            .map_or(PacketMode::None, backend::VpnHandle::packet_mode)
    }

    pub(crate) fn bind_indices(&self, want_vpn: bool) -> Option<(u32, u32)> {
        if !want_vpn {
            return None;
        }
        self.handle.as_ref()?.bind_indices()
    }

    pub(crate) fn phys_dns(&self, want_vpn: bool) -> Vec<IpAddr> {
        if !want_vpn {
            return Vec::new();
        }
        self.handle
            .as_ref()
            .map_or_else(Vec::new, backend::VpnHandle::phys_dns)
    }

    pub(crate) fn attach_transport(
        &mut self,
        want_vpn: bool,
        transport: ChildTransport,
    ) -> anyhow::Result<()> {
        #[cfg(not(target_os = "windows"))]
        {
            let _ = want_vpn;
            match transport {
                ChildTransport::None => Ok(()),
                ChildTransport::Stdio { .. } => {
                    anyhow::bail!("unexpected stdio transport for an fd-based VPN")
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            match (want_vpn, self.handle.as_ref(), transport) {
                (false, _, ChildTransport::None) => Ok(()),
                (true, Some(handle), ChildTransport::Stdio { stdin, stdout }) => {
                    let session = handle.start_session()?;
                    self.pump = Some(backend::Pump::start(session, stdin, stdout));
                    Ok(())
                }
                (true, Some(_), ChildTransport::None) => {
                    anyhow::bail!("Windows VPN engine did not expose its packet transport")
                }
                (false, _, ChildTransport::Stdio { .. }) => {
                    anyhow::bail!("proxy-mode engine unexpectedly exposed a VPN transport")
                }
                (true, None, _) => anyhow::bail!("Windows VPN backend is not active"),
            }
        }
    }

    pub(crate) fn stop_transport(&mut self) {
        #[cfg(target_os = "windows")]
        {
            self.pump = None;
        }
    }

    pub(crate) fn network_probe(&self) -> Option<NetworkProbe> {
        self.handle.as_ref().map(|handle| NetworkProbe {
            generation: self.generation,
            snapshot: backend::network_snapshot(handle),
        })
    }

    pub(crate) fn cleanup(&mut self) {
        self.stop_transport();
        if let Some(handle) = self.handle.take() {
            backend::cleanup(handle);
            self.generation = self.generation.wrapping_add(1);
        }
    }
}

pub(crate) fn cleanup_stale() {
    backend::cleanup_stale();
}

pub(crate) fn check_network(probe: NetworkProbe) -> CheckedNetwork {
    CheckedNetwork {
        generation: probe.generation,
        action: backend::network_check(&probe.snapshot),
    }
}

pub(crate) async fn wait_network_change() {
    backend::wait_network_change().await;
}
