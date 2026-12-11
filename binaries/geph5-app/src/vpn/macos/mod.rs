//! macOS full-tunnel VPN backend: a `utun` device, split `/1` routes that steer
//! all traffic into it, an interface-scoped default route for `IP_BOUND_IF`
//! loop prevention, a sentinel DNS, and a fail-closed PF kill switch.

use std::{
    collections::HashSet,
    ffi::CString,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    process::Command,
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context, bail};
use futures_concurrency::future::Race as _;

use crate::platform::PacketMode;

mod firewall;
mod sysconfig;

const TUN_V4: &str = "100.64.0.1";
// Global-scope (2000::/3), NOT fd00::/8 ULA: RFC 6724 won't pair a ULA source
// with global v6 destinations, so a ULA address makes macOS suppress AAAA.
// 2001:db8::/32 (RFC 3849) is never routed on the public internet.
const TUN_V6: &str = "2001:db8:6765::1";
const TUN_V6_PREFIX: &str = "64";
const TUN_MTU: &str = "16384";

const V4_SPLITS: [&str; 2] = ["0.0.0.0/1", "128.0.0.0/1"];
const V6_SPLITS: [&str; 2] = ["::/1", "8000::/1"];

// IPv4-only sentinel DNS: exits currently reject IPv6 UDP (`UDP only supports
// ipv4 for now`), so advertising an IPv6 sentinel stalls mDNSResponder before
// falling back to `1.1.1.1`. `1.1.1.1` answers both A and AAAA queries.
const SENTINEL_DNS: [&str; 1] = ["1.1.1.1"];
const STALE_DNS_MARKERS: [&str; 2] = ["1.1.1.1", "2606:4700:4700::1111"];

// Darwin utun control-socket constants (<sys/sys_domain.h>, <net/if_utun.h>).
const PF_SYSTEM: libc::c_int = 32;
const SYSPROTO_CONTROL: libc::c_int = 2;
const AF_SYSTEM: u8 = 32;
const AF_SYS_CONTROL: u16 = 2;
const UTUN_OPT_IFNAME: libc::c_int = 2;
const CTLIOCGINFO: libc::c_ulong = 0xC064_4E03;
const UTUN_CONTROL_NAME: &[u8] = b"com.apple.net.utun_control";
const PF_ROUTE: libc::c_int = 17;

#[repr(C)]
struct CtlInfo {
    ctl_id: u32,
    ctl_name: [libc::c_char; 96],
}

#[repr(C)]
struct SockaddrCtl {
    sc_len: u8,
    sc_family: u8,
    ss_sysaddr: u16,
    sc_id: u32,
    sc_unit: u32,
    sc_reserved: [u32; 5],
}

#[derive(Clone, PartialEq, Eq)]
struct PhysIface {
    if4: u32,
    if6: u32,
    v4_gw: (String, Ipv4Addr),
    v6_gw: Option<(String, Ipv6Addr)>,
    v4_service_id: String,
}

/// Owns the utun fd and live macOS VPN teardown state across engine restarts.
pub(super) struct VpnHandle {
    tun: OwnedFd,
    ifname: String,
    phys: PhysIface,
    dns_backup: sysconfig::DnsBackup,
    pf_state: Option<firewall::PfState>,
    v6_presence_path: Option<String>,
}

impl VpnHandle {
    pub(super) fn packet_mode(&self) -> PacketMode {
        PacketMode::Fd(self.tun.as_raw_fd())
    }

    pub(super) fn bind_indices(&self) -> Option<(u32, u32)> {
        Some((self.phys.if4, self.phys.if6))
    }

    pub(super) fn phys_dns(&self) -> Vec<IpAddr> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (_, prior) in &self.dns_backup {
            for s in prior.iter().flatten() {
                if let Ok(ip) = s.parse::<IpAddr>()
                    && seen.insert(ip)
                {
                    out.push(ip);
                }
            }
        }
        out
    }

    fn apply(&mut self, phys: PhysIface, uid: u32, allow_lan: bool, initial: bool) -> anyhow::Result<()> {
        let ifname = self.ifname.clone();

        // Install/refresh fail-closed PF kill switch before touching capture routes.
        let pf = firewall::apply(&ifname, uid, allow_lan).context("applying PF kill switch")?;
        if initial {
            self.pf_state = Some(pf);
        }

        run("ifconfig", &[&ifname, "inet", TUN_V4, TUN_V4, "mtu", TUN_MTU, "up"])
            .context("configuring utun IPv4")?;
        let _ = run("ifconfig", &[&ifname, "inet6", TUN_V6, "prefixlen", TUN_V6_PREFIX, "up"]);

        upsert_split_routes(&ifname)?;
        add_scoped_default(&phys).context("installing interface-scoped default route")?;
        if !initial && self.phys != phys {
            del_scoped_default(&self.phys);
        }
        self.phys = phys;

        if initial {
            self.dns_backup = sysconfig::set_sentinel_dns(&SENTINEL_DNS, &STALE_DNS_MARKERS);
        } else {
            sysconfig::reassert_sentinel_dns(&SENTINEL_DNS);
        }

        if let Some(old) = self.v6_presence_path.take()
            && !old.contains(&self.phys.v4_service_id)
        {
            sysconfig::remove_ipv6_presence(&old);
        }
        self.v6_presence_path =
            sysconfig::publish_ipv6_presence(&self.phys.v4_service_id, &ifname, TUN_V6);
        Ok(())
    }

    fn cleanup(&mut self) {
        if let Some(state) = self.pf_state.take() {
            firewall::teardown(state);
        }
        if let Some(path) = self.v6_presence_path.take() {
            sysconfig::remove_ipv6_presence(&path);
        }
        sysconfig::restore_dns(&self.dns_backup);
        del_scoped_default(&self.phys);
        delete_split_routes();

        let (ifn, gw) = &self.phys.v4_gw;
        if let Err(error) = restore_default_route(*gw) {
            tracing::warn!(
                %error,
                gateway = %gw,
                interface = %ifn,
                "could not restore physical default route after VPN teardown"
            );
        }
    }
}

pub(super) fn setup(allow_lan: bool, service_user: Option<(u32, u32)>) -> anyhow::Result<VpnHandle> {
    let (uid, _) = service_user.context("macOS VPN requires a service user")?;
    let phys = physical_iface().context("discovering physical interface")?;
    let (tun, ifname) = create_utun().context("creating utun device")?;
    let mut handle = scopeguard::guard(
        VpnHandle {
            tun,
            ifname,
            phys: phys.clone(),
            dns_backup: Vec::new(),
            pf_state: None,
            v6_presence_path: None,
        },
        |mut h| h.cleanup(),
    );
    handle.apply(phys, uid, allow_lan, true)?;
    Ok(scopeguard::ScopeGuard::into_inner(handle))
}

pub(super) fn reconcile(
    handle: &mut VpnHandle,
    allow_lan: bool,
    service_user: Option<(u32, u32)>,
) -> anyhow::Result<()> {
    let (uid, _) = service_user.context("macOS VPN requires a service user")?;
    // Fall back to last-known physical interface if the live default is transiently down.
    let phys = match physical_iface() {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!("keeping last-known physical interface; rediscovery failed: {e:#}");
            handle.phys.clone()
        }
    };
    handle.apply(phys, uid, allow_lan, false)
}

pub(super) fn cleanup(mut handle: VpnHandle) {
    handle.cleanup();
}

pub(super) fn cleanup_stale() {
    firewall::teardown_stale();
    delete_split_routes();
    sysconfig::cleanup_stale_dns(&STALE_DNS_MARKERS);
    sysconfig::cleanup_stale_ipv6_presence(TUN_V6);
}

#[derive(Clone)]
pub(super) struct NetworkSnapshot {
    phys: PhysIface,
}

pub(super) fn network_snapshot(handle: &VpnHandle) -> NetworkSnapshot {
    NetworkSnapshot {
        phys: handle.phys.clone(),
    }
}

pub(super) fn network_check(snapshot: &NetworkSnapshot) -> super::NetworkAction {
    let Ok(cur) = physical_iface() else {
        return super::NetworkAction::Healthy;
    };
    if cur.if4 != snapshot.phys.if4
        || cur.v4_gw != snapshot.phys.v4_gw
        || !scoped_default_ok(&snapshot.phys)
    {
        return super::NetworkAction::Reconcile;
    }
    super::NetworkAction::Healthy
}

pub(super) async fn wait_network_change() {
    static ROUTE_CHANGED: OnceLock<Arc<tokio::sync::Notify>> = OnceLock::new();
    let route_changed = ROUTE_CHANGED.get_or_init(|| {
        let notify = Arc::new(tokio::sync::Notify::new());
        let tx = notify.clone();
        std::thread::spawn(move || route_change_loop(|| tx.notify_one()));
        notify
    });
    let on_route = async {
        route_changed.notified().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    (on_route, tokio::time::sleep(Duration::from_secs(60)))
        .race()
        .await;
}

// ---- Routing helpers via `/sbin/route -n` ----

// Always try `add` before `change`: on BSD/Darwin, `route change` does a
// longest-prefix match and will silently overwrite the global `default` route
// if the exact `/1` or `-ifscope` entry does not exist yet.
fn route_upsert(args: &[&str]) -> anyhow::Result<()> {
    let mut add = vec!["-n", "add"];
    add.extend_from_slice(args);
    if run("/sbin/route", &add).is_ok() {
        return Ok(());
    }
    let mut change = vec!["-n", "change"];
    change.extend_from_slice(args);
    run("/sbin/route", &change)
}

fn route_get(args: &[&str]) -> Option<(Option<String>, Option<String>)> {
    let mut full = vec!["-n", "get"];
    full.extend_from_slice(args);
    let out = cmd_output("/sbin/route", &full).ok()?;
    let (mut gw, mut ifn) = (None, None);
    for line in out.lines() {
        let trimmed = line.trim();
        if let Some(v) = trimmed.strip_prefix("gateway:") {
            gw = Some(v.trim().to_string());
        } else if let Some(v) = trimmed.strip_prefix("interface:") {
            ifn = Some(v.trim().to_string());
        }
    }
    Some((gw, ifn))
}

fn upsert_split_routes(ifname: &str) -> anyhow::Result<()> {
    for net in V4_SPLITS {
        route_upsert(&["-net", net, "-interface", ifname])
            .with_context(|| format!("installing split route {net} via {ifname}"))?;
    }
    for net in V6_SPLITS {
        if let Err(error) = route_upsert(&["-inet6", net, "-interface", ifname]) {
            tracing::warn!(%net, ifname, %error, "IPv6 split route failed; IPv6 will not be tunneled");
        }
    }
    Ok(())
}

fn delete_split_routes() {
    for net in V4_SPLITS {
        let _ = run("/sbin/route", &["-n", "delete", "-net", net]);
    }
    for net in V6_SPLITS {
        let _ = run("/sbin/route", &["-n", "delete", "-inet6", net]);
    }
}

fn format_v6_gw(gw: Ipv6Addr, ifname: &str) -> String {
    if (gw.segments()[0] & 0xffc0) == 0xfe80 {
        format!("{gw}%{ifname}")
    } else {
        gw.to_string()
    }
}

fn add_scoped_default(phys: &PhysIface) -> anyhow::Result<()> {
    let (ifn, gw) = &phys.v4_gw;
    let gw_s = gw.to_string();
    route_upsert(&["-ifscope", ifn, "default", &gw_s])
        .with_context(|| format!("scoped default via {gw} on {ifn}"))?;
    if let Some((ifn6, gw6)) = &phys.v6_gw {
        let gw6_s = format_v6_gw(*gw6, ifn6);
        let _ = route_upsert(&["-inet6", "-ifscope", ifn6, "default", &gw6_s]);
    }
    Ok(())
}

fn del_scoped_default(phys: &PhysIface) {
    let _ = run("/sbin/route", &["-n", "delete", "-ifscope", &phys.v4_gw.0, "default"]);
    if let Some((ifn6, _)) = &phys.v6_gw {
        let _ = run("/sbin/route", &["-n", "delete", "-inet6", "-ifscope", ifn6, "default"]);
    }
}

fn scoped_default_ok(phys: &PhysIface) -> bool {
    let (ifn, gw) = &phys.v4_gw;
    match route_get(&["-ifscope", ifn, "1.1.1.1"]) {
        Some((Some(got_gw), Some(got_ifn))) => got_gw == gw.to_string() && got_ifn == *ifn,
        _ => false,
    }
}

fn restore_default_route(gw: Ipv4Addr) -> anyhow::Result<()> {
    if let Some((_, Some(ifn))) = route_get(&["default"]) {
        if !is_tunnel_iface(&ifn) {
            return Ok(());
        }
        let _ = run("/sbin/route", &["-n", "delete", "default"]);
    }
    tracing::warn!(gateway = %gw, "physical default route missing after VPN teardown; restoring it");
    let gw_s = gw.to_string();
    run("/sbin/route", &["-n", "add", "default", &gw_s]).context("re-adding physical default route")
}

// ---- Physical interface discovery, utun, and PF_ROUTE monitor ----

fn physical_iface() -> anyhow::Result<PhysIface> {
    let v4 = sysconfig::primary_v4()?;
    let if4 = iface_index(&v4.ifname)?;
    let (if6, v6_gw) = match sysconfig::primary_v6() {
        Ok(v6) => (iface_index(&v6.ifname).unwrap_or(if4), Some((v6.ifname, v6.router))),
        Err(_) => (if4, None),
    };
    Ok(PhysIface {
        if4,
        if6,
        v4_gw: (v4.ifname, v4.router),
        v6_gw,
        v4_service_id: v4.service_id,
    })
}

fn is_tunnel_iface(name: &str) -> bool {
    name.starts_with("utun") || name.starts_with("ipsec")
}

fn iface_index(name: &str) -> anyhow::Result<u32> {
    let c = CString::new(name)?;
    let idx = unsafe { libc::if_nametoindex(c.as_ptr()) };
    if idx == 0 {
        bail!("if_nametoindex({name}) failed");
    }
    Ok(idx)
}

fn create_utun() -> anyhow::Result<(OwnedFd, String)> {
    let fd = unsafe { libc::socket(PF_SYSTEM, libc::SOCK_DGRAM, SYSPROTO_CONTROL) };
    if fd < 0 {
        return Err(io::Error::last_os_error()).context("socket(PF_SYSTEM)");
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    let mut info = CtlInfo {
        ctl_id: 0,
        ctl_name: [0; 96],
    };
    for (i, b) in UTUN_CONTROL_NAME.iter().enumerate() {
        info.ctl_name[i] = *b as libc::c_char;
    }
    if unsafe { libc::ioctl(owned.as_raw_fd(), CTLIOCGINFO, &mut info as *mut CtlInfo) } < 0 {
        return Err(io::Error::last_os_error()).context("ioctl(CTLIOCGINFO)");
    }

    let sc = SockaddrCtl {
        sc_len: std::mem::size_of::<SockaddrCtl>() as u8,
        sc_family: AF_SYSTEM,
        ss_sysaddr: AF_SYS_CONTROL,
        sc_id: info.ctl_id,
        sc_unit: 0,
        sc_reserved: [0; 5],
    };
    let rc = unsafe {
        libc::connect(
            owned.as_raw_fd(),
            &sc as *const SockaddrCtl as *const libc::sockaddr,
            std::mem::size_of::<SockaddrCtl>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error()).context("connect(utun control)");
    }

    let mut name_buf = [0u8; 64];
    let mut name_len = name_buf.len() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            owned.as_raw_fd(),
            SYSPROTO_CONTROL,
            UTUN_OPT_IFNAME,
            name_buf.as_mut_ptr() as *mut libc::c_void,
            &mut name_len,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error()).context("getsockopt(UTUN_OPT_IFNAME)");
    }
    let end = name_buf.iter().position(|&b| b == 0).unwrap_or(name_buf.len());
    let ifname = String::from_utf8_lossy(&name_buf[..end]).into_owned();

    unsafe {
        libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }
    Ok((owned, ifname))
}

fn route_change_loop(mut on_change: impl FnMut()) {
    let fd = unsafe { libc::socket(PF_ROUTE, libc::SOCK_RAW, 0) };
    if fd < 0 {
        tracing::warn!("could not open PF_ROUTE socket; relying on periodic VPN checks only");
        return;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut buf = [0u8; 4096];
    loop {
        let n = unsafe {
            libc::read(
                fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n <= 0 {
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        on_change();
    }
}

fn run(cmd: &str, args: &[&str]) -> anyhow::Result<()> {
    cmd_output(cmd, args).map(|_| ())
}

fn cmd_output(cmd: &str, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("spawning {cmd}"))?;
    if !out.status.success() {
        bail!(
            "`{cmd} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::{format_v6_gw, is_tunnel_iface, route_get};

    #[test]
    fn tunnel_ifaces_are_never_physical() {
        assert!(is_tunnel_iface("utun0"));
        assert!(is_tunnel_iface("ipsec0"));
        assert!(!is_tunnel_iface("en0"));
        assert!(!is_tunnel_iface("bridge0"));
    }

    #[test]
    fn link_local_v6_gateway_gets_interface_zone() {
        assert_eq!(format_v6_gw("fe80::1".parse().unwrap(), "en0"), "fe80::1%en0");
        assert_eq!(
            format_v6_gw("2606:4700::1".parse().unwrap(), "en0"),
            "2606:4700::1"
        );
    }

    #[test]
    fn live_route_get_default() {
        if let Some((_, ifn)) = route_get(&["default"]) {
            assert!(ifn.is_some());
        }
    }
}
