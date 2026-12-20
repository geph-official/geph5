use std::ffi::CStr;
use std::ffi::c_char;
use std::ffi::c_int;
use std::io::Write;

pub use broker::broker_client;
pub use broker::{BrokerSource, TunneledBrokerSource};
use bytes::Bytes;
pub use client::Client;
pub use client::{BrokerKeys, Config, LoggingConfig};
pub use geph5_broker_protocol::ExitConstraint;
use nanorpc::JrpcRequest;
use nanorpc::RpcTransport;
use once_cell::sync::OnceCell;

mod auth;
mod bound_dialer;
mod broker;
mod bw_accounting;
mod bw_token;
mod china;
mod client;
mod control_prot;
mod database;
mod device_metadata;
mod dial_logging;
mod early_death;
mod http_proxy;
mod litecopy;
pub mod logging;
mod session;

mod get_dialer;
mod pac;
mod port_forward;
mod route_cache;
mod socks5;
mod spoof_dns;
mod stats;
mod taskpool;
mod timeout;
mod traffcount;
mod tunneled_http;
mod updates;
mod vpn;

// C interface

static CLIENT: OnceCell<Client> = OnceCell::new();

/// # Safety
/// `cfg` must point to a NUL-terminated string. On Unix a nonnegative
/// `vpn_fd` must transfer exclusive ownership of an open descriptor on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn start_client(cfg: *const c_char, vpn_fd: c_int) -> libc::c_int {
    // A panic here aborts the whole process (which may be a NetworkExtension),
    // so malformed input must produce an error code, never an unwrap.
    let Ok(cfg_str) = unsafe { CStr::from_ptr(cfg) }.to_str() else {
        return -5; // not UTF-8
    };
    let cfg: Config = match serde_json::from_str(cfg_str) {
        Ok(cfg) => cfg,
        Err(err) => {
            tracing::error!(err = %err, "start_client got invalid config JSON");
            return -6;
        }
    };

    #[cfg(unix)]
    let vpn_fd = (vpn_fd >= 0).then(|| {
        use std::os::fd::{FromRawFd, OwnedFd};
        // SAFETY: the C caller transfers this descriptor after config validation.
        unsafe { OwnedFd::from_raw_fd(vpn_fd) }
    });
    #[cfg(not(unix))]
    let vpn_fd: Option<i32> = {
        let _ = vpn_fd;
        None
    };

    CLIENT.get_or_init(|| Client::start_with_vpn_fd(cfg, vpn_fd));

    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn daemon_rpc(
    jrpc_req: *const c_char,
    out_buf: *mut c_char,
    out_buflen: c_int,
) -> c_int {
    // See start_client: never panic across the FFI boundary.
    let Ok(req_str) = unsafe { CStr::from_ptr(jrpc_req) }.to_str() else {
        return -5; // not UTF-8
    };
    let jrpc: JrpcRequest = match serde_json::from_str(req_str) {
        Ok(jrpc) => jrpc,
        Err(err) => {
            tracing::error!(err = %err, req = req_str, "daemon_rpc got invalid JSON-RPC");
            return -6;
        }
    };

    if let Some(client) = CLIENT.get() {
        let ctrl = client.control_client().0;
        if let Ok(response) = geph5_rt::block_on(async move { ctrl.call_raw(jrpc).await }) {
            let Ok(response_json) = serde_json::to_string(&response) else {
                return -7;
            };
            let Ok(response_c) = std::ffi::CString::new(response_json) else {
                return -7;
            };
            let bytes = response_c.as_bytes_with_nul();

            unsafe { fill_buffer(out_buf, out_buflen, bytes) }
        } else {
            -2 // jrpc error
        }
    } else {
        -1 // daemon not started
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn send_pkt(pkt: *const c_char, pkt_len: c_int) -> c_int {
    let slice: &'static [u8] =
        unsafe { std::slice::from_raw_parts(pkt as *mut u8, pkt_len as usize) };
    if let Some(client) = CLIENT.get()
        && let Ok(_) = geph5_rt::block_on(client.send_vpn_packet(Bytes::copy_from_slice(slice)))
    {
        return 0;
    }
    -1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn recv_pkt(out_buf: *mut c_char, out_buflen: c_int) -> c_int {
    if let Some(client) = CLIENT.get()
        && let Ok(pkt) = geph5_rt::block_on(client.recv_vpn_packet())
    {
        return unsafe { fill_buffer(out_buf, out_buflen, &pkt) };
    }
    -1
}

unsafe fn fill_buffer(buffer: *mut c_char, buflen: c_int, output: &[u8]) -> c_int {
    let mut slice = unsafe { std::slice::from_raw_parts_mut(buffer as *mut u8, buflen as usize) };
    if output.len() < slice.len() {
        if slice.write_all(output).is_err() {
            tracing::debug!("writing to buffer failed!");
            -4
        } else {
            output.len() as c_int
        }
    } else {
        tracing::debug!(" buffer not big enough!");
        -3
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        ffi::CString,
        net::{Ipv4Addr, SocketAddr},
    };

    const CONTROL_ADDR: SocketAddr =
        SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 12222);

    pub const PAC_ADDR: SocketAddr =
        SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 12223);

    const SOCKS5_ADDR: SocketAddr =
        SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 9909);

    pub const HTTP_ADDR: SocketAddr =
        SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 9910);

    #[test]
    fn test_clib() {
        let cfg = super::Config {
            // These fields are the base defaults:
            socks5_listen: Some(SOCKS5_ADDR),
            http_proxy_listen: Some(HTTP_ADDR),
            control_listen: Some(CONTROL_ADDR),
            control_listen_unix: None,
            control_listen_pipe: None,
            exit_constraint: super::ExitConstraint::Auto,
            allow_direct: false,
            diagnostic_route: None,
            port_forward: vec![],
            cache: None,
            logging: Default::default(),
            broker: Some(BrokerSource::Race(vec![
                BrokerSource::Fronted {
                    front: "https://www.cdn77.com/".into(),
                    host: "1826209743.rsc.cdn77.org".into(),
                    override_dns: None,
                },
                BrokerSource::Fronted {
                    front: "https://fonts.bunny.net/".into(),
                    host: "geph-broker-d5ff98b7.b-cdn.net".into(),
                    override_dns: None,
                },
                BrokerSource::Fronted {
                    front: "https://gcore.com/".into(),
                    host: "broker-gcore.geph.io".into(),
                    override_dns: None,
                },
            ])),
            tunneled_broker: None,
            broker_keys: Some(BrokerKeys {
                master: "88c1d2d4197bed815b01a22cadfc6c35aa246dddb553682037a118aebfaa3954".into(),
                mizaru_free: "0558216cbab7a9c46f298f4c26e171add9af87d0694988b8a8fe52ee932aa754"
                    .into(),
                mizaru_plus: "cf6f58868c6d9459b3a63bc2bd86165631b3e916bad7f62b578cd9614e0bcb3b"
                    .into(),
                mizaru_bw: "".to_string(),
            }),
            // Values that can be overridden by `args`:
            spoof_dns: false,
            passthrough_china: false,
            allow_lan: true,
            dry_run: false,
            credentials: geph5_broker_protocol::Credential::Secret(String::new()),
            sess_metadata: Default::default(),
            task_limit: None,
            pac_listen: Some(PAC_ADDR),
        };
        let cfg_str = CString::new(serde_json::to_string(&cfg).unwrap()).unwrap();
        let cfg_ptr = cfg_str.as_ptr();

        let start_client_ret = unsafe { start_client(cfg_ptr, -1) };
        assert!(start_client_ret == 0);

        // call daemon_rpc;
        for _ in 0..2 {
            let cred = geph5_broker_protocol::Credential::Secret(String::new());
            let jrpc_req = JrpcRequest {
                jsonrpc: "2.0".into(),
                method: "broker_rpc".into(),
                params: vec![
                    json!("get_user_info_by_cred"),
                    serde_json::to_value(vec![cred]).unwrap(),
                ]
                .into(),
                id: nanorpc::JrpcId::Number(1),
            };
            let jrpc_req_str = CString::new(serde_json::to_string(&jrpc_req).unwrap()).unwrap();
            let jrpc_req_ptr = jrpc_req_str.as_ptr();
            // Allocate a buffer for the response
            let mut out_buf = vec![0; 1024 * 128]; // Adjust size as needed
            let out_buf_ptr = out_buf.as_mut_ptr();

            let rpc_ret = unsafe { daemon_rpc(jrpc_req_ptr, out_buf_ptr, out_buf.len() as _) };
            println!("daemon_rpc retcode = {rpc_ret}");
            assert!(rpc_ret >= 0);
            let output = unsafe { CStr::from_ptr(out_buf_ptr) }.to_str().unwrap();
            println!("daemon_rpc output = {output}");
            let resp: nanorpc::JrpcResponse = serde_json::from_str(output).unwrap();
            assert!(resp.error.is_none(), "daemon_rpc error: {:?}", resp.error);
            geph5_rt::block_on(async {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await
            });
        }
    }
}
