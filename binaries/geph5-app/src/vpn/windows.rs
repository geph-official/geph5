//! Windows full-tunnel VPN backend: a manager-owned WinTUN device, `/1` split
//! default routes into it, a DNS sentinel, a dynamic fail-closed WFP kill switch
//! (see [`firewall`]), and a stdio packet pump to the engine child.
//!
//! All host network configuration runs in-process via IP Helper (`iphlpapi`),
//! avoiding `netsh`/`powershell` subprocesses (and wintun's broken netsh DNS
//! probe). Loop prevention is per-process via `IP_UNICAST_IF` (`GEPH_VPN_BIND_IF4/6`)
//! plus the engine's loopback broker forwarder.

mod firewall;

use std::{
    ffi::c_void,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    process::{ChildStdin, ChildStdout},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use anyhow::{Context, bail};
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NOT_FOUND, ERROR_OBJECT_ALREADY_EXISTS, ERROR_SUCCESS, NO_ERROR},
    NetworkManagement::{
        IpHelper::{
            CreateIpForwardEntry2, CreateUnicastIpAddressEntry, DNS_INTERFACE_SETTINGS,
            DNS_INTERFACE_SETTINGS_VERSION1, DNS_SETTING_IPV6, DNS_SETTING_NAMESERVER,
            DeleteIpForwardEntry2, FreeMibTable, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST,
            GAA_FLAG_SKIP_UNICAST, GetAdaptersAddresses, GetIfEntry2, GetIpForwardTable2,
            GetIpInterfaceEntry, IP_ADAPTER_ADDRESSES_LH, InitializeIpForwardEntry,
            InitializeIpInterfaceEntry, InitializeUnicastIpAddressEntry, MIB_IF_ROW2,
            MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2, MIB_IPINTERFACE_ROW,
            MIB_UNICASTIPADDRESS_ROW, SetInterfaceDnsSettings,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{
        ADDRESS_FAMILY, AF_INET, AF_INET6, AF_UNSPEC, IN_ADDR, IN_ADDR_0, IN6_ADDR, IN6_ADDR_0,
        SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_INET,
    },
};
use wintun::{Adapter, Session, Wintun};

use crate::platform::PacketMode;
use firewall::WfpKillSwitch;

const TUN_NAME: &str = "Geph";
const TUN_V4_ADDR: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 1);
const TUN_V4_PREFIX: u8 = 10;
const TUN_V6_ADDR: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x6765, 0, 0, 0, 0, 0, 1);
const TUN_V6_PREFIX: u8 = 64;
const TUN_MTU: usize = 16384;
const RING_CAPACITY: u32 = 0x40_0000; // 4 MiB

const V4_SPLIT: [(Ipv4Addr, u8); 2] = [
    (Ipv4Addr::new(0, 0, 0, 0), 1),
    (Ipv4Addr::new(128, 0, 0, 0), 1),
];
const V6_SPLIT: [(Ipv6Addr, u8); 2] = [
    (Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0), 1),
    (Ipv6Addr::new(0x8000, 0, 0, 0, 0, 0, 0, 0), 1),
];

// IPv4-only sentinel DNS: exits currently reject IPv6 UDP (`UDP only supports
// ipv4 for now`), so advertising an IPv6 DNS server on the metric-5 WinTUN
// interface causes Windows `dnscache` to stall ~10s retrying v6 DNS on fresh
// connects before falling back to `1.1.1.1`. `1.1.1.1` answers both A and AAAA.
fn sentinel_dns() -> [IpAddr; 1] {
    [IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))]
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PhysIface {
    index4: u32,
    index6: u32,
}

/// Persistent VPN state held by the manager across engine-child restarts.
pub(super) struct VpnHandle {
    // Field drop order matters: drop the dynamic WFP session before tearing down
    // the adapter, and keep `wintun` alive until after `adapter` drops.
    firewall: Option<WfpKillSwitch>,
    adapter: Arc<Adapter>,
    #[allow(dead_code)]
    wintun: Wintun,
    phys: PhysIface,
}

impl VpnHandle {
    pub(super) fn packet_mode(&self) -> PacketMode {
        PacketMode::Stdio
    }

    pub(super) fn bind_indices(&self) -> Option<(u32, u32)> {
        Some((self.phys.index4, self.phys.index6))
    }

    pub(super) fn phys_dns(&self) -> Vec<IpAddr> {
        physical_dns_servers(&[self.phys.index4, self.phys.index6])
    }

    fn luid(&self) -> u64 {
        unsafe { self.adapter.get_luid().Value }
    }

    pub(super) fn start_session(&self) -> anyhow::Result<Arc<Session>> {
        Ok(Arc::new(
            self.adapter
                .start_session(RING_CAPACITY)
                .context("start wintun session")?,
        ))
    }
}

pub(super) fn setup(allow_lan: bool, _service_user: Option<(u32, u32)>) -> anyhow::Result<VpnHandle> {
    let phys = physical_iface(None).context("discovering physical interface")?;
    let wintun = unsafe { wintun::load() }.map_err(|e| anyhow::anyhow!("load wintun.dll: {e}"))?;
    // Pass `None` for the requested GUID so WinTUN generates a fresh one and
    // cannot collide with a phantom devnode after an unclean termination.
    let adapter = match Adapter::open(&wintun, TUN_NAME) {
        Ok(existing) => existing,
        Err(_) => Adapter::create(&wintun, TUN_NAME, TUN_NAME, None)
            .map_err(|e| anyhow::anyhow!("create wintun adapter: {e}"))?,
    };
    let luid = unsafe { adapter.get_luid().Value };
    configure_adapter(&adapter, luid)?;

    // Install fail-closed kill switch before adding capture routes.
    let firewall = WfpKillSwitch::install(&geph_app_ids(), luid, allow_lan)
        .context("install kill switch")?;
    ensure_split_routes(luid)?;

    Ok(VpnHandle {
        firewall: Some(firewall),
        adapter,
        wintun,
        phys,
    })
}

pub(super) fn reconcile(
    handle: &mut VpnHandle,
    allow_lan: bool,
    _service_user: Option<(u32, u32)>,
) -> anyhow::Result<()> {
    let luid = handle.luid();
    let phys = physical_iface(Some(luid)).context("discovering physical interface")?;
    configure_adapter(&handle.adapter, luid)?;
    // Commit a new dynamic WFP session before dropping the old one (zero-gap handoff).
    let next_fw = WfpKillSwitch::install(&geph_app_ids(), luid, allow_lan)
        .context("reconcile kill switch")?;
    handle.firewall = Some(next_fw);
    ensure_split_routes(luid)?;
    handle.phys = phys;
    Ok(())
}

pub(super) fn cleanup(mut handle: VpnHandle) {
    // Lift the kill switch first, then remove DNS + routes before closing WinTUN.
    handle.firewall.take();
    let _ = set_tun_dns(handle.adapter.get_guid(), &[]);
    delete_split_routes(handle.luid());
    drop(handle);
}

pub(super) fn cleanup_stale() {
    // Dynamic WFP sessions and WinTUN adapters auto-clean on process exit, so
    // only a stranded non-dynamic sublayer from an older crashed build needs purging.
    firewall::purge_legacy_sublayer();
}

#[derive(Clone)]
pub(super) struct NetworkSnapshot {
    tun_luid: u64,
    phys: PhysIface,
}

pub(super) fn network_snapshot(handle: &VpnHandle) -> NetworkSnapshot {
    NetworkSnapshot {
        tun_luid: handle.luid(),
        phys: handle.phys.clone(),
    }
}

pub(super) fn network_check(snapshot: &NetworkSnapshot) -> super::NetworkAction {
    match physical_iface(Some(snapshot.tun_luid)) {
        Ok(current) if current != snapshot.phys => super::NetworkAction::Reconcile,
        _ => super::NetworkAction::Healthy,
    }
}

pub(super) async fn wait_network_change() {
    tokio::time::sleep(Duration::from_secs(10)).await;
}

fn configure_adapter(adapter: &Adapter, luid: u64) -> anyhow::Result<()> {
    set_unicast_address(luid, IpAddr::V4(TUN_V4_ADDR), TUN_V4_PREFIX)
        .context("assign tun IPv4 address")?;
    let _ = set_unicast_address(luid, IpAddr::V6(TUN_V6_ADDR), TUN_V6_PREFIX);
    let _ = adapter.set_mtu(TUN_MTU);
    let _ = set_tun_dns(adapter.get_guid(), &sentinel_dns());
    Ok(())
}

fn physical_iface(exclude_luid: Option<u64>) -> anyhow::Result<PhysIface> {
    let index4 = default_route_ifindex(AF_INET, exclude_luid)
        .context("could not find the IPv4 default-route interface")?;
    let index6 = default_route_ifindex(AF_INET6, exclude_luid).unwrap_or(index4);
    Ok(PhysIface { index4, index6 })
}

fn ensure_split_routes(luid: u64) -> anyhow::Result<()> {
    for (addr, prefix) in V4_SPLIT {
        add_route(luid, IpAddr::V4(addr), prefix)
            .with_context(|| format!("add tun route {addr}/{prefix}"))?;
    }
    for (addr, prefix) in V6_SPLIT {
        let _ = add_route(luid, IpAddr::V6(addr), prefix);
    }
    Ok(())
}

fn delete_split_routes(luid: u64) {
    for (addr, prefix) in V4_SPLIT {
        let _ = delete_route(luid, IpAddr::V4(addr), prefix);
    }
    for (addr, prefix) in V6_SPLIT {
        let _ = delete_route(luid, IpAddr::V6(addr), prefix);
    }
}

fn geph_app_ids() -> Vec<std::path::PathBuf> {
    let mut ids = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        ids.push(exe);
    }
    ids.push(crate::platform::engine_bin_path());
    ids
}

// ---- IP Helper (iphlpapi) host-network configuration ----

/// Set (or clear, with an empty list) the tun adapter's DNS servers directly via
/// `SetInterfaceDnsSettings`, avoiding wintun's broken netsh fallback (~12s probe).
fn set_tun_dns(guid: u128, servers: &[IpAddr]) -> anyhow::Result<()> {
    let guid = windows_sys::core::GUID::from_u128(guid);
    let v4: Vec<String> = servers.iter().filter(|ip| ip.is_ipv4()).map(ToString::to_string).collect();
    let v6: Vec<String> = servers.iter().filter(|ip| ip.is_ipv6()).map(ToString::to_string).collect();
    for (list, v6_flag) in [(v4, 0u64), (v6, DNS_SETTING_IPV6 as u64)] {
        let joined: Vec<u16> = list.join(",").encode_utf16().chain(std::iter::once(0)).collect();
        let settings = DNS_INTERFACE_SETTINGS {
            Version: DNS_INTERFACE_SETTINGS_VERSION1,
            Flags: DNS_SETTING_NAMESERVER as u64 | v6_flag,
            Domain: std::ptr::null_mut(),
            NameServer: joined.as_ptr() as *mut u16,
            SearchList: std::ptr::null_mut(),
            RegistrationEnabled: 0,
            RegisterAdapterName: 0,
            EnableLLMNR: 0,
            QueryAdapterName: 0,
            ProfileNameServer: std::ptr::null_mut(),
        };
        let code = unsafe { SetInterfaceDnsSettings(guid, &settings) };
        if code != NO_ERROR {
            bail!("SetInterfaceDnsSettings(ipv6={}) failed: 0x{code:08X}", v6_flag != 0);
        }
    }
    Ok(())
}

fn write_sockaddr_inet(dst: &mut SOCKADDR_INET, ip: IpAddr) {
    match ip {
        IpAddr::V4(v4) => {
            let mut sa: SOCKADDR_IN = unsafe { std::mem::zeroed() };
            sa.sin_family = AF_INET;
            sa.sin_addr = IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_addr: u32::from_ne_bytes(v4.octets()),
                },
            };
            dst.Ipv4 = sa;
        }
        IpAddr::V6(v6) => {
            let mut sa: SOCKADDR_IN6 = unsafe { std::mem::zeroed() };
            sa.sin6_family = AF_INET6;
            sa.sin6_addr = IN6_ADDR {
                u: IN6_ADDR_0 { Byte: v6.octets() },
            };
            dst.Ipv6 = sa;
        }
    }
}

fn unspecified_like(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    }
}

fn set_unicast_address(luid: u64, ip: IpAddr, prefix: u8) -> anyhow::Result<()> {
    let mut row: MIB_UNICASTIPADDRESS_ROW = unsafe { std::mem::zeroed() };
    unsafe { InitializeUnicastIpAddressEntry(&mut row) };
    row.InterfaceLuid.Value = luid;
    write_sockaddr_inet(&mut row.Address, ip);
    row.OnLinkPrefixLength = prefix;
    let code = unsafe { CreateUnicastIpAddressEntry(&row) };
    if code == NO_ERROR || code == ERROR_OBJECT_ALREADY_EXISTS {
        Ok(())
    } else {
        bail!("CreateUnicastIpAddressEntry({ip}/{prefix}) failed: 0x{code:08X}");
    }
}

fn add_route(luid: u64, dest: IpAddr, prefix: u8) -> anyhow::Result<()> {
    let mut row: MIB_IPFORWARD_ROW2 = unsafe { std::mem::zeroed() };
    unsafe { InitializeIpForwardEntry(&mut row) };
    row.InterfaceLuid.Value = luid;
    write_sockaddr_inet(&mut row.DestinationPrefix.Prefix, dest);
    row.DestinationPrefix.PrefixLength = prefix;
    write_sockaddr_inet(&mut row.NextHop, unspecified_like(dest));
    let code = unsafe { CreateIpForwardEntry2(&row) };
    if code == NO_ERROR || code == ERROR_OBJECT_ALREADY_EXISTS {
        Ok(())
    } else {
        bail!("CreateIpForwardEntry2({dest}/{prefix}) failed: 0x{code:08X}");
    }
}

fn delete_route(luid: u64, dest: IpAddr, prefix: u8) -> anyhow::Result<()> {
    let mut row: MIB_IPFORWARD_ROW2 = unsafe { std::mem::zeroed() };
    row.InterfaceLuid.Value = luid;
    write_sockaddr_inet(&mut row.DestinationPrefix.Prefix, dest);
    row.DestinationPrefix.PrefixLength = prefix;
    write_sockaddr_inet(&mut row.NextHop, unspecified_like(dest));
    let code = unsafe { DeleteIpForwardEntry2(&row) };
    if code == NO_ERROR || code == ERROR_NOT_FOUND {
        Ok(())
    } else {
        bail!("DeleteIpForwardEntry2({dest}/{prefix}) failed: 0x{code:08X}");
    }
}

/// Interface index of the lowest effective-metric (`route_metric + interface_metric`)
/// default route on an operationally-up, non-loopback adapter. Our own capture
/// routes are `/1`, so the exact `/0` filter never selects them.
fn default_route_ifindex(family: ADDRESS_FAMILY, exclude_luid: Option<u64>) -> Option<u32> {
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    let code = unsafe { GetIpForwardTable2(family, &mut table) };
    if code != NO_ERROR || table.is_null() {
        return None;
    }
    let mut best: Option<(u32, u32)> = None;
    unsafe {
        let count = (*table).NumEntries as usize;
        let rows = std::ptr::addr_of!((*table).Table) as *const MIB_IPFORWARD_ROW2;
        for i in 0..count {
            let row = &*rows.add(i);
            if row.DestinationPrefix.PrefixLength != 0
                || row.DestinationPrefix.Prefix.si_family != family
                || row.Loopback != 0
                || exclude_luid == Some(row.InterfaceLuid.Value)
            {
                continue;
            }
            let mut if_row: MIB_IF_ROW2 = std::mem::zeroed();
            if_row.InterfaceLuid = row.InterfaceLuid;
            if GetIfEntry2(&mut if_row) != NO_ERROR || if_row.OperStatus != IfOperStatusUp {
                continue;
            }
            let mut ip_if: MIB_IPINTERFACE_ROW = std::mem::zeroed();
            InitializeIpInterfaceEntry(&mut ip_if);
            ip_if.Family = family;
            ip_if.InterfaceLuid = row.InterfaceLuid;
            let iface_metric = if GetIpInterfaceEntry(&mut ip_if) == NO_ERROR {
                ip_if.Metric
            } else {
                0
            };
            let effective_metric = row.Metric.saturating_add(iface_metric);
            if best.is_none_or(|(m, _)| effective_metric < m) {
                best = Some((effective_metric, row.InterfaceIndex));
            }
        }
        FreeMibTable(table as *const c_void);
    }
    best.map(|(_, idx)| idx)
}

fn physical_dns_servers(indices: &[u32]) -> Vec<IpAddr> {
    let flags = GAA_FLAG_SKIP_UNICAST | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST;
    let mut size: u32 = 16 * 1024;
    let mut buf: Vec<u8> = Vec::new();
    let mut out: Vec<IpAddr> = Vec::new();
    for _ in 0..3 {
        buf.resize(size as usize, 0);
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
        if ret == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if ret != ERROR_SUCCESS {
            return out;
        }
        let mut adapter = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !adapter.is_null() {
            let a = unsafe { &*adapter };
            let if4 = unsafe { a.Anonymous1.Anonymous.IfIndex };
            if indices.contains(&if4) || indices.contains(&a.Ipv6IfIndex) {
                let mut dns = a.FirstDnsServerAddress;
                while !dns.is_null() {
                    let d = unsafe { &*dns };
                    if let Some(ip) = unsafe { sockaddr_to_ip(d.Address.lpSockaddr) }
                        && !out.contains(&ip)
                    {
                        out.push(ip);
                    }
                    dns = d.Next;
                }
            }
            adapter = a.Next;
        }
        return out;
    }
    out
}

unsafe fn sockaddr_to_ip(sa: *const SOCKADDR) -> Option<IpAddr> {
    if sa.is_null() {
        return None;
    }
    match unsafe { (*sa).sa_family } {
        AF_INET => {
            let sin = sa as *const SOCKADDR_IN;
            let bytes = unsafe { (*sin).sin_addr.S_un.S_addr }.to_ne_bytes();
            Some(IpAddr::V4(Ipv4Addr::from(bytes)))
        }
        AF_INET6 => {
            let sin6 = sa as *const SOCKADDR_IN6;
            let bytes = unsafe { (*sin6).sin6_addr.u.Byte };
            Some(IpAddr::V6(Ipv6Addr::from(bytes)))
        }
        _ => None,
    }
}

/// Stdio packet pump bridging the WinTUN session and one engine child's
/// stdin/stdout (16-bit big-endian length framing).
pub(super) struct Pump {
    session: Arc<Session>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Pump {
    pub(super) fn start(
        session: Arc<Session>,
        child_stdin: ChildStdin,
        child_stdout: ChildStdout,
    ) -> Pump {
        let stop = Arc::new(AtomicBool::new(false));
        let up = {
            let session = session.clone();
            let stop = stop.clone();
            std::thread::spawn(move || pump_up(session, child_stdin, stop))
        };
        let dn = {
            let session = session.clone();
            let stop = stop.clone();
            std::thread::spawn(move || pump_down(session, child_stdout, stop))
        };
        Pump {
            session,
            stop,
            threads: vec![up, dn],
        }
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.session.shutdown();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

fn pump_up(session: Arc<Session>, mut child_stdin: ChildStdin, stop: Arc<AtomicBool>) {
    let mut frame = vec![0u8; 2 + u16::MAX as usize];
    while !stop.load(Ordering::SeqCst) {
        let packet = match session.receive_blocking() {
            Ok(p) => p,
            Err(_) => break,
        };
        let bytes = packet.bytes();
        let len = std::cmp::min(bytes.len(), u16::MAX as usize);
        frame[..2].copy_from_slice(&(len as u16).to_be_bytes());
        frame[2..2 + len].copy_from_slice(&bytes[..len]);
        if child_stdin.write_all(&frame[..2 + len]).is_err() {
            break;
        }
    }
}

fn pump_down(session: Arc<Session>, mut child_stdout: ChildStdout, stop: Arc<AtomicBool>) {
    let mut len_buf = [0u8; 2];
    while !stop.load(Ordering::SeqCst) {
        if child_stdout.read_exact(&mut len_buf).is_err() {
            break;
        }
        let len = u16::from_be_bytes(len_buf);
        if len == 0 {
            continue;
        }
        let Ok(mut packet) = session.allocate_send_packet(len) else {
            break;
        };
        if child_stdout.read_exact(packet.bytes_mut()).is_err() {
            break;
        }
        session.send_packet(packet);
    }
}
