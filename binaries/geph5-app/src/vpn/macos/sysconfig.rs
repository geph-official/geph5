//! macOS `SCDynamicStore` integration: physical-egress discovery, sentinel DNS
//! overrides (`State:` + `Setup:`), and IPv6-presence publication so
//! `mDNSResponder` requests AAAA records even on IPv4-only physical networks.

use std::net::{Ipv4Addr, Ipv6Addr};

use anyhow::{Context, anyhow, bail};
use system_configuration::{
    core_foundation::{
        array::CFArray,
        base::TCFType,
        dictionary::CFDictionary,
        number::CFNumber,
        string::CFString,
    },
    dynamic_store::{SCDynamicStore, SCDynamicStoreBuilder},
};

const GLOBAL_V4: &str = "State:/Network/Global/IPv4";
const GLOBAL_V6: &str = "State:/Network/Global/IPv6";
const SETUP_GLOBAL_V4: &str = "Setup:/Network/Global/IPv4";
const STATE_V4_PATTERN: &str = "State:/Network/Service/.*/IPv4";
const STATE_V6_PATTERN: &str = "State:/Network/Service/.*/IPv6";
const STATE_DNS_PATTERN: &str = "State:/Network/Service/.*/DNS";
const STATE_V4_PREFIX: &str = "State:/Network/Service/";
const STATE_V4_SUFFIX: &str = "/IPv4";
const SERVER_ADDRESSES: &str = "ServerAddresses";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PrimaryV4 {
    pub(super) ifname: String,
    pub(super) router: Ipv4Addr,
    pub(super) service_id: String,
}

pub(super) struct PrimaryV6 {
    pub(super) ifname: String,
    pub(super) router: Ipv6Addr,
}

/// Per touched DNS key (`State:` and `Setup:`): its path and prior servers
/// (`None` = key had no prior override or held our sentinel → remove on restore).
pub(super) type DnsBackup = Vec<(String, Option<Vec<String>>)>;

fn store() -> SCDynamicStore {
    SCDynamicStoreBuilder::new("io.geph.manager.vpn").build()
}

fn get_dict(store: &SCDynamicStore, key: &str) -> Option<CFDictionary> {
    store
        .get(CFString::new(key))?
        .downcast_into::<CFDictionary>()
}

fn dict_string(dict: &CFDictionary, key: &str) -> Option<String> {
    let v = dict.find(CFString::new(key).as_CFType().as_CFTypeRef() as *const _)?;
    let s = unsafe { CFString::wrap_under_get_rule(*v as *const _) };
    Some(s.to_string())
}

fn dict_strings(dict: &CFDictionary, key: &str) -> Option<Vec<String>> {
    let v = dict.find(CFString::new(key).as_CFType().as_CFTypeRef() as *const _)?;
    let arr = unsafe { CFArray::<CFString>::wrap_under_get_rule(*v as *const _) };
    Some(arr.iter().map(|s| s.to_string()).collect())
}

fn get_keys(store: &SCDynamicStore, pattern: &str) -> Vec<String> {
    store
        .get_keys(pattern)
        .map(|keys| keys.iter().map(|k| k.to_string()).collect())
        .unwrap_or_default()
}

// ---- Physical-egress discovery ----

fn global_state(store: &SCDynamicStore, key: &str) -> Option<(String, String, String)> {
    let dict = get_dict(store, key)?;
    Some((
        dict_string(&dict, "PrimaryInterface")?,
        dict_string(&dict, "Router")?,
        dict_string(&dict, "PrimaryService")?,
    ))
}

fn parse_v4(ifname: String, router: String, service_id: String) -> anyhow::Result<PrimaryV4> {
    if super::is_tunnel_iface(&ifname) {
        bail!("primary IPv4 interface is a tunnel ({ifname})");
    }
    let router: Ipv4Addr = router
        .parse()
        .with_context(|| format!("primary IPv4 router {router:?} is not an IPv4 address"))?;
    Ok(PrimaryV4 {
        ifname,
        router,
        service_id,
    })
}

fn service_id_from_v4_path(path: &str) -> Option<&str> {
    path.strip_prefix(STATE_V4_PREFIX)?
        .strip_suffix(STATE_V4_SUFFIX)
        .filter(|id| !id.is_empty() && !id.contains('/'))
}

fn choose_service_v4(
    mut candidates: Vec<PrimaryV4>,
    configured_order: &[String],
) -> Option<PrimaryV4> {
    candidates.sort_by(|a, b| {
        let rank = |id: &str| {
            configured_order
                .iter()
                .position(|x| x == id)
                .unwrap_or(usize::MAX)
        };
        rank(&a.service_id)
            .cmp(&rank(&b.service_id))
            .then_with(|| a.service_id.cmp(&b.service_id))
    });
    candidates.into_iter().next()
}

fn physical_service_v4(store: &SCDynamicStore) -> Option<PrimaryV4> {
    let candidates = get_keys(store, STATE_V4_PATTERN)
        .into_iter()
        .filter_map(|path| {
            let service_id = service_id_from_v4_path(&path)?.to_string();
            let dict = get_dict(store, &path)?;
            let ifname = dict_string(&dict, "InterfaceName")
                .or_else(|| dict_string(&dict, "ConfirmedInterfaceName"))?;
            let router = dict_string(&dict, "Router")?;
            parse_v4(ifname, router, service_id).ok()
        })
        .collect();
    let order = get_dict(store, SETUP_GLOBAL_V4)
        .and_then(|d| dict_strings(&d, "ServiceOrder"))
        .unwrap_or_default();
    choose_service_v4(candidates, &order)
}

pub(super) fn primary_v4() -> anyhow::Result<PrimaryV4> {
    let store = store();
    let global_res = global_state(&store, GLOBAL_V4)
        .context("no primary IPv4 service — not connected to a network?")
        .and_then(|(ifn, router, id)| parse_v4(ifn, router, id));
    match global_res {
        Ok(primary) => Ok(primary),
        Err(global_error) => match physical_service_v4(&store) {
            Some(primary) => {
                tracing::debug!(
                    error = %global_error,
                    interface = %primary.ifname,
                    router = %primary.router,
                    service_id = %primary.service_id,
                    "using active physical IPv4 service behind tunnel primary"
                );
                Ok(primary)
            }
            None => Err(anyhow!(
                "{global_error:#}; no active physical IPv4 service with an IP router was found"
            )),
        },
    }
}

pub(super) fn primary_v6() -> anyhow::Result<PrimaryV6> {
    let store = store();
    let (ifname, router, _) =
        global_state(&store, GLOBAL_V6).context("no primary IPv6 service")?;
    if super::is_tunnel_iface(&ifname) {
        bail!("primary IPv6 interface is a tunnel ({ifname})");
    }
    let addr = router.split('%').next().unwrap_or(&router);
    let router: Ipv6Addr = addr
        .parse()
        .with_context(|| format!("primary IPv6 router {router:?} is not an IPv6 address"))?;
    Ok(PrimaryV6 { ifname, router })
}

// ---- Sentinel DNS (State: + Setup:) ----
// Both keys matter: a State:-only override stays scoped to the physical NIC and
// gets dropped by the PF port-53 guard; Setup: makes it the unscoped default.

fn state_to_setup_path(state_path: &str) -> Option<String> {
    state_path
        .strip_prefix("State:/")
        .map(|rest| format!("Setup:/{rest}"))
}

fn all_dns_paths(store: &SCDynamicStore) -> Vec<String> {
    let mut paths = get_keys(store, STATE_DNS_PATTERN);
    let setups: Vec<String> = paths.iter().filter_map(|p| state_to_setup_path(p)).collect();
    paths.extend(setups);
    paths
}

fn set_dns_servers(store: &SCDynamicStore, path: &str, servers: &[&str]) -> bool {
    let addrs = CFArray::from_CFTypes(&servers.iter().map(|s| CFString::new(s)).collect::<Vec<_>>());
    let dict = CFDictionary::from_CFType_pairs(&[(
        CFString::new(SERVER_ADDRESSES),
        addrs.as_CFType(),
    )]);
    store.set(CFString::new(path), dict.to_untyped())
}

pub(super) fn set_sentinel_dns(servers: &[&str], stale_markers: &[&str]) -> DnsBackup {
    let store = store();
    let mut backup = Vec::new();
    for path in all_dns_paths(&store) {
        let prior = get_dict(&store, &path)
            .and_then(|d| dict_strings(&d, SERVER_ADDRESSES))
            .filter(|cur| !cur.iter().any(|s| stale_markers.contains(&s.as_str())));
        set_dns_servers(&store, &path, servers);
        backup.push((path, prior));
    }
    backup
}

pub(super) fn reassert_sentinel_dns(servers: &[&str]) {
    let store = store();
    for path in all_dns_paths(&store) {
        set_dns_servers(&store, &path, servers);
    }
}

pub(super) fn restore_dns(backup: &DnsBackup) {
    let store = store();
    for (path, prior) in backup {
        match prior {
            Some(servers) => {
                let refs: Vec<&str> = servers.iter().map(|s| s.as_str()).collect();
                set_dns_servers(&store, path, &refs);
            }
            None => {
                let _ = store.remove(CFString::new(path));
            }
        }
    }
}

pub(super) fn cleanup_stale_dns(stale_markers: &[&str]) {
    let store = store();
    for path in all_dns_paths(&store) {
        if let Some(servers) = get_dict(&store, &path).and_then(|d| dict_strings(&d, SERVER_ADDRESSES))
            && servers.iter().any(|s| stale_markers.contains(&s.as_str()))
        {
            let _ = store.remove(CFString::new(&path));
        }
    }
}

// ---- IPv6 presence claim on primary service ----

pub(super) fn publish_ipv6_presence(service_id: &str, tun_ifname: &str, tun_v6: &str) -> Option<String> {
    let path = format!("State:/Network/Service/{service_id}/IPv6");
    let addrs = CFArray::from_CFTypes(&[CFString::new(tun_v6)]);
    let prefixes = CFArray::from_CFTypes(&[CFNumber::from(64i32)]);
    let dict = CFDictionary::from_CFType_pairs(&[
        (CFString::new("Addresses"), addrs.as_CFType()),
        (CFString::new("PrefixLength"), prefixes.as_CFType()),
        (CFString::new("InterfaceName"), CFString::new(tun_ifname).as_CFType()),
        (CFString::new("Router"), CFString::new(tun_v6).as_CFType()),
    ]);
    store()
        .set(CFString::new(&path), dict.to_untyped())
        .then_some(path)
}

pub(super) fn remove_ipv6_presence(path: &str) {
    let _ = store().remove(CFString::new(path));
}

pub(super) fn cleanup_stale_ipv6_presence(marker: &str) {
    let store = store();
    for path in get_keys(&store, STATE_V6_PATTERN) {
        let has_marker = get_dict(&store, &path)
            .and_then(|d| dict_strings(&d, "Addresses"))
            .is_some_and(|addrs| addrs.iter().any(|s| s.starts_with(marker)));
        if has_marker {
            let _ = store.remove(CFString::new(&path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(service_id: &str, ifname: &str, router: [u8; 4]) -> PrimaryV4 {
        PrimaryV4 {
            ifname: ifname.to_string(),
            router: Ipv4Addr::from(router),
            service_id: service_id.to_string(),
        }
    }

    #[test]
    fn parses_only_v4_service_paths_and_setup_twins() {
        assert_eq!(
            service_id_from_v4_path("State:/Network/Service/WIFI-ID/IPv4"),
            Some("WIFI-ID")
        );
        assert_eq!(
            service_id_from_v4_path("State:/Network/Service/WIFI-ID/IPv6"),
            None
        );
        assert_eq!(service_id_from_v4_path("State:/Network/Global/IPv4"), None);
        assert_eq!(
            state_to_setup_path("State:/Network/Service/ABC-123/DNS").as_deref(),
            Some("Setup:/Network/Service/ABC-123/DNS")
        );
        assert_eq!(state_to_setup_path("Setup:/Network/Service/X/DNS"), None);
    }

    #[test]
    fn physical_service_order_ignores_stale_tunnels_and_is_deterministic() {
        let candidates = vec![
            candidate("WIFI", "en1", [192, 168, 1, 1]),
            candidate("ETHERNET", "en0", [10, 0, 0, 1]),
        ];
        let order = vec![
            "STALE-UTUN-1".to_string(),
            "ETHERNET".to_string(),
            "WIFI".to_string(),
        ];
        let selected = choose_service_v4(candidates, &order).unwrap();
        assert_eq!(selected.service_id, "ETHERNET");

        let candidates2 = vec![
            candidate("SERVICE-B", "en1", [192, 168, 1, 1]),
            candidate("SERVICE-A", "en0", [10, 0, 0, 1]),
        ];
        assert_eq!(choose_service_v4(candidates2, &[]).unwrap().service_id, "SERVICE-A");
        assert!(parse_v4("utun6".into(), "10.0.0.1".into(), "VPN".into()).is_err());
        assert!(parse_v4("en1".into(), "link#17".into(), "WIFI".into()).is_err());
    }

    #[test]
    fn live_primary_v4() {
        if let Ok(p) = primary_v4() {
            assert!(!super::super::is_tunnel_iface(&p.ifname));
            assert!(!p.ifname.is_empty());
        }
    }
}
