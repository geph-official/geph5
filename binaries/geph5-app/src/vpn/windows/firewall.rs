//! Windows Filtering Platform (WFP) fail-closed kill switch.
//!
//! Each `WfpKillSwitch` owns a **dynamic** WFP session (`FWPM_SESSION_FLAG_DYNAMIC`)
//! with a unique sublayer key:
//! - Filters stay active across engine-child restarts and crashes (owned by the
//!   manager process, not the child).
//! - Reconciling creates and commits a fresh dynamic session *before* dropping
//!   the old one, giving an atomic, zero-gap policy handoff.
//! - Dropping `WfpKillSwitch` — or a crash / hard termination of the manager
//!   process — closes the handle, and Windows BFE automatically removes the
//!   sublayer and every filter so the machine can never be left blackholed.
//!
//! Filter ladder at `FWPM_LAYER_ALE_AUTH_CONNECT_V4/V6` (descending weight):
//!   15: permit loopback
//!   14: permit geph manager + engine by app-id
//!   13: permit egress on the WinTUN interface (by LUID)
//!   12: permit DHCP / DHCPv6
//!   11: block port 53 (DNS-leak guard, weighted *above* LAN permit)
//!   10: if `allow_lan`, permit RFC1918 / link-local / ULA
//!    0: default block (fail-closed)

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::NetworkManagement::WindowsFilteringPlatform::*;
use windows_sys::Win32::System::Rpc::RPC_C_AUTHN_WINNT;
use windows_sys::core::GUID;

const IPPROTO_UDP: u8 = 17;

const W_LOOPBACK: u8 = 15;
const W_APPID: u8 = 14;
const W_WINTUN: u8 = 13;
const W_DHCP: u8 = 12;
const W_DNS_BLOCK: u8 = 11;
const W_LAN: u8 = 10;
const W_DEFAULT_BLOCK: u8 = 0;

const V6_LOOPBACK: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
const V6_ULA: [u8; 16] = [0xfc, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]; // fc00::/7
const V6_LINK_LOCAL: [u8; 16] = [0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]; // fe80::/10

/// Sublayer GUID used by older pre-dynamic builds of `geph5-app`.
const LEGACY_SUBLAYER_KEY: GUID = GUID::from_u128(0x6765_7068_0000_0000_0000_0000_0000_0002);

static NEXT_SUBLAYER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Owns a live dynamic WFP session. Dropping it closes the engine handle and
/// causes BFE to atomically remove the sublayer and all its filters.
pub(super) struct WfpKillSwitch {
    engine: HANDLE,
}

// WFP engine handles are RPC client context handles and safe to send across threads.
unsafe impl Send for WfpKillSwitch {}

impl Drop for WfpKillSwitch {
    fn drop(&mut self) {
        unsafe {
            FwpmEngineClose0(self.engine);
        }
        tracing::info!("WFP kill switch removed");
    }
}

impl WfpKillSwitch {
    /// Open a dynamic WFP session and atomically commit the complete filter set.
    pub(super) fn install(
        geph_app_ids: &[PathBuf],
        wintun_luid: u64,
        allow_lan: bool,
    ) -> anyhow::Result<Self> {
        let engine = open_dynamic_engine()?;
        let guard = scopeguard::guard(engine, |h| unsafe {
            FwpmEngineClose0(h);
        });

        let sublayer_key = next_sublayer_key();
        check(
            unsafe { FwpmTransactionBegin0(engine, 0) },
            "FwpmTransactionBegin0",
        )?;
        let commit = build_filters(engine, sublayer_key, geph_app_ids, wintun_luid, allow_lan)
            .and_then(|()| {
                check(
                    unsafe { FwpmTransactionCommit0(engine) },
                    "FwpmTransactionCommit0",
                )
            });
        if let Err(err) = commit {
            unsafe {
                let _ = FwpmTransactionAbort0(engine);
            }
            return Err(err);
        }

        let engine = scopeguard::ScopeGuard::into_inner(guard);
        tracing::info!(
            wintun_luid,
            allow_lan,
            app_ids = ?geph_app_ids,
            "WFP kill switch installed (dynamic session; fail-closed; DNS-leak guard active)"
        );
        Ok(Self { engine })
    }
}

fn next_sublayer_key() -> GUID {
    let pid = std::process::id() as u128;
    let seq = NEXT_SUBLAYER_SEQ.fetch_add(1, Ordering::Relaxed) as u128;
    GUID::from_u128(0x6765_7068_0000_0000_0000_0000_0000_0000 | (pid << 64) | seq)
}

fn open_dynamic_engine() -> anyhow::Result<HANDLE> {
    let mut name = wide("Geph kill switch");
    let mut engine: HANDLE = std::ptr::null_mut();
    let code = unsafe {
        let mut session: FWPM_SESSION0 = std::mem::zeroed();
        session.displayData = FWPM_DISPLAY_DATA0 {
            name: name.as_mut_ptr(),
            description: std::ptr::null_mut(),
        };
        session.flags = FWPM_SESSION_FLAG_DYNAMIC;
        FwpmEngineOpen0(
            std::ptr::null(),
            RPC_C_AUTHN_WINNT,
            std::ptr::null(),
            &session,
            &mut engine,
        )
    };
    check(code, "FwpmEngineOpen0")?;
    Ok(engine)
}

/// Best-effort removal of a stranded non-dynamic sublayer left behind by an
/// older build of `geph5-app` that crashed or was hard-killed prior to upgrade.
/// Returns immediately if the legacy sublayer is not present.
pub(super) fn purge_legacy_sublayer() {
    let mut engine: HANDLE = std::ptr::null_mut();
    let code = unsafe {
        FwpmEngineOpen0(
            std::ptr::null(),
            RPC_C_AUTHN_WINNT,
            std::ptr::null(),
            std::ptr::null(),
            &mut engine,
        )
    };
    if code != 0 {
        return;
    }
    let _close = scopeguard::guard(engine, |h| unsafe {
        FwpmEngineClose0(h);
    });

    let mut sublayer: *mut FWPM_SUBLAYER0 = std::ptr::null_mut();
    if unsafe { FwpmSubLayerGetByKey0(engine, &LEGACY_SUBLAYER_KEY, &mut sublayer) } != 0 {
        return;
    }
    unsafe { FwpmFreeMemory0(&mut (sublayer as *mut core::ffi::c_void)) };

    tracing::info!("found legacy non-dynamic WFP sublayer; purging");
    for layer in [
        FWPM_LAYER_ALE_AUTH_CONNECT_V4,
        FWPM_LAYER_ALE_AUTH_CONNECT_V6,
    ] {
        let mut template: FWPM_FILTER_ENUM_TEMPLATE0 = unsafe { std::mem::zeroed() };
        template.layerKey = layer;
        template.enumType = FWP_FILTER_ENUM_FULLY_CONTAINED;
        template.actionMask = 0xFFFF_FFFF;
        let mut enum_handle: HANDLE = std::ptr::null_mut();
        if unsafe { FwpmFilterCreateEnumHandle0(engine, &template, &mut enum_handle) } != 0 {
            continue;
        }
        loop {
            let mut entries: *mut *mut FWPM_FILTER0 = std::ptr::null_mut();
            let mut count = 0u32;
            if unsafe { FwpmFilterEnum0(engine, enum_handle, 64, &mut entries, &mut count) } != 0
                || count == 0
            {
                break;
            }
            for i in 0..count as usize {
                let f = unsafe { *entries.add(i) };
                if !f.is_null() && unsafe { guid_eq(&(*f).subLayerKey, &LEGACY_SUBLAYER_KEY) } {
                    let _ = unsafe { FwpmFilterDeleteById0(engine, (*f).filterId) };
                }
            }
            unsafe { FwpmFreeMemory0(&mut (entries as *mut core::ffi::c_void)) };
        }
        let _ = unsafe { FwpmFilterDestroyEnumHandle0(engine, enum_handle) };
    }
    let _ = unsafe { FwpmSubLayerDeleteByKey0(engine, &LEGACY_SUBLAYER_KEY) };
}

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

fn build_filters(
    engine: HANDLE,
    sublayer_key: GUID,
    geph_app_ids: &[PathBuf],
    wintun_luid: u64,
    allow_lan: bool,
) -> anyhow::Result<()> {
    let mut sl_name = wide("Geph kill switch");
    let code = unsafe {
        let mut sublayer: FWPM_SUBLAYER0 = std::mem::zeroed();
        sublayer.subLayerKey = sublayer_key;
        sublayer.displayData = FWPM_DISPLAY_DATA0 {
            name: sl_name.as_mut_ptr(),
            description: std::ptr::null_mut(),
        };
        sublayer.weight = 0xFFFF;
        FwpmSubLayerAdd0(engine, &sublayer, std::ptr::null_mut())
    };
    check(code, "FwpmSubLayerAdd0")?;

    // Resolve each geph image path once; fail closed if any cannot be resolved so
    // the engine can never end up self-blocked behind the default-block rule.
    let mut app_blobs = scopeguard::guard(
        Vec::<*mut FWP_BYTE_BLOB>::with_capacity(geph_app_ids.len()),
        |mut blobs| {
            for blob in blobs.drain(..) {
                unsafe { FwpmFreeMemory0(&mut (blob as *mut core::ffi::c_void)) };
            }
        },
    );
    for path in geph_app_ids {
        let blob = app_id_blob(path).map_err(|e| {
            anyhow::anyhow!("could not resolve WFP app-id for {}: {e}", path.display())
        })?;
        app_blobs.push(blob);
    }

    install_family(engine, sublayer_key, false, &app_blobs, wintun_luid, allow_lan)?;
    install_family(engine, sublayer_key, true, &app_blobs, wintun_luid, allow_lan)?;
    Ok(())
}

fn install_family(
    engine: HANDLE,
    sublayer_key: GUID,
    v6: bool,
    app_blobs: &[*mut FWP_BYTE_BLOB],
    wintun_luid: u64,
    allow_lan: bool,
) -> anyhow::Result<()> {
    let layer = if v6 {
        FWPM_LAYER_ALE_AUTH_CONNECT_V6
    } else {
        FWPM_LAYER_ALE_AUTH_CONNECT_V4
    };

    // 1. Loopback
    if v6 {
        let mut v = FWP_V6_ADDR_AND_MASK { addr: V6_LOOPBACK, prefixLength: 128 };
        let c = [cond(&FWPM_CONDITION_IP_REMOTE_ADDRESS, FWP_V6_ADDR_MASK, FWP_CONDITION_VALUE0_0 { v6AddrMask: &mut v })];
        add_filter(engine, sublayer_key, layer, FWP_ACTION_PERMIT, W_LOOPBACK, &c, "loopback")?;
    } else {
        let mut v = FWP_V4_ADDR_AND_MASK { addr: 0x7F00_0000, mask: 0xFF00_0000 };
        let c = [cond(&FWPM_CONDITION_IP_REMOTE_ADDRESS, FWP_V4_ADDR_MASK, FWP_CONDITION_VALUE0_0 { v4AddrMask: &mut v })];
        add_filter(engine, sublayer_key, layer, FWP_ACTION_PERMIT, W_LOOPBACK, &c, "loopback")?;
    }

    // 2. Geph manager + engine executables
    for &blob in app_blobs {
        let c = [cond(&FWPM_CONDITION_ALE_APP_ID, FWP_BYTE_BLOB_TYPE, FWP_CONDITION_VALUE0_0 { byteBlob: blob })];
        add_filter(engine, sublayer_key, layer, FWP_ACTION_PERMIT, W_APPID, &c, "geph-app")?;
    }

    // 3. Egress on the WinTUN interface
    {
        let mut luid = wintun_luid;
        let c = [cond(&FWPM_CONDITION_IP_LOCAL_INTERFACE, FWP_UINT64, FWP_CONDITION_VALUE0_0 { uint64: &mut luid })];
        add_filter(engine, sublayer_key, layer, FWP_ACTION_PERMIT, W_WINTUN, &c, "on-wintun")?;
    }

    // 4. DHCP / DHCPv6 so leases renew cleanly
    {
        let dhcp_port: u16 = if v6 { 547 } else { 67 };
        let c = [
            cond(&FWPM_CONDITION_IP_PROTOCOL, FWP_UINT8, FWP_CONDITION_VALUE0_0 { uint8: IPPROTO_UDP }),
            cond(&FWPM_CONDITION_IP_REMOTE_PORT, FWP_UINT16, FWP_CONDITION_VALUE0_0 { uint16: dhcp_port }),
        ];
        add_filter(engine, sublayer_key, layer, FWP_ACTION_PERMIT, W_DHCP, &c, "dhcp")?;
    }

    // 5. Block :53 to anything not permitted above (DNS-leak guard, above LAN permit)
    {
        let c = [cond(&FWPM_CONDITION_IP_REMOTE_PORT, FWP_UINT16, FWP_CONDITION_VALUE0_0 { uint16: 53 })];
        add_filter(engine, sublayer_key, layer, FWP_ACTION_BLOCK, W_DNS_BLOCK, &c, "dns-leak-guard")?;
    }

    // 6. Optional LAN permit
    if allow_lan {
        if v6 {
            for (addr, prefix) in [(V6_ULA, 7u8), (V6_LINK_LOCAL, 10u8)] {
                let mut v = FWP_V6_ADDR_AND_MASK { addr, prefixLength: prefix };
                let c = [cond(&FWPM_CONDITION_IP_REMOTE_ADDRESS, FWP_V6_ADDR_MASK, FWP_CONDITION_VALUE0_0 { v6AddrMask: &mut v })];
                add_filter(engine, sublayer_key, layer, FWP_ACTION_PERMIT, W_LAN, &c, "lan")?;
            }
        } else {
            for (addr, mask) in [
                (0x0A00_0000u32, 0xFF00_0000u32), // 10.0.0.0/8
                (0xAC10_0000, 0xFFF0_0000),       // 172.16.0.0/12
                (0xC0A8_0000, 0xFFFF_0000),       // 192.168.0.0/16
                (0xA9FE_0000, 0xFFFF_0000),       // 169.254.0.0/16 link-local
            ] {
                let mut v = FWP_V4_ADDR_AND_MASK { addr, mask };
                let c = [cond(&FWPM_CONDITION_IP_REMOTE_ADDRESS, FWP_V4_ADDR_MASK, FWP_CONDITION_VALUE0_0 { v4AddrMask: &mut v })];
                add_filter(engine, sublayer_key, layer, FWP_ACTION_PERMIT, W_LAN, &c, "lan")?;
            }
        }
    }

    // 7. Default block (fail-closed)
    add_filter(engine, sublayer_key, layer, FWP_ACTION_BLOCK, W_DEFAULT_BLOCK, &[], "default-block")
}

fn cond(field: &GUID, ty: FWP_DATA_TYPE, val: FWP_CONDITION_VALUE0_0) -> FWPM_FILTER_CONDITION0 {
    FWPM_FILTER_CONDITION0 {
        fieldKey: *field,
        matchType: FWP_MATCH_EQUAL,
        conditionValue: FWP_CONDITION_VALUE0 {
            r#type: ty,
            Anonymous: val,
        },
    }
}

fn add_filter(
    engine: HANDLE,
    sublayer_key: GUID,
    layer: GUID,
    action: FWP_ACTION_TYPE,
    weight: u8,
    conditions: &[FWPM_FILTER_CONDITION0],
    label: &str,
) -> anyhow::Result<()> {
    let mut name = wide(&format!("Geph: {label}"));
    let mut id: u64 = 0;
    let code = unsafe {
        let mut filter: FWPM_FILTER0 = std::mem::zeroed();
        filter.displayData = FWPM_DISPLAY_DATA0 {
            name: name.as_mut_ptr(),
            description: std::ptr::null_mut(),
        };
        filter.layerKey = layer;
        filter.subLayerKey = sublayer_key;
        filter.flags = FWPM_FILTER_FLAG_NONE;
        filter.weight = FWP_VALUE0 {
            r#type: FWP_UINT8,
            Anonymous: FWP_VALUE0_0 { uint8: weight },
        };
        filter.action.r#type = action;
        filter.numFilterConditions = conditions.len() as u32;
        filter.filterCondition = if conditions.is_empty() {
            std::ptr::null_mut()
        } else {
            conditions.as_ptr() as *mut FWPM_FILTER_CONDITION0
        };
        FwpmFilterAdd0(engine, &filter, std::ptr::null_mut(), &mut id)
    };
    check(code, "FwpmFilterAdd0").map_err(|e| anyhow::anyhow!("{e} (filter: {label})"))
}

fn app_id_blob(path: &Path) -> anyhow::Result<*mut FWP_BYTE_BLOB> {
    let wpath = wide(&path.to_string_lossy());
    let mut blob: *mut FWP_BYTE_BLOB = std::ptr::null_mut();
    let code = unsafe { FwpmGetAppIdFromFileName0(wpath.as_ptr(), &mut blob) };
    check(code, "FwpmGetAppIdFromFileName0")?;
    Ok(blob)
}

fn check(code: u32, what: &str) -> anyhow::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        anyhow::bail!("{what} failed: 0x{code:08X}")
    }
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}
