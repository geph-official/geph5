use anyctx::AnyCtx;
use anyhow::Context;
use geph5_misc_rpc::tunnel_command::{RichTunnelCommand, RichTunnelResponse, TunnelCommand};
use geph5_rt::TimeoutExt;
use std::{
    net::{IpAddr, SocketAddr},
    str::FromStr,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use crate::{
    Config,
    china::is_chinese_host,
    spoof_dns::fake_dns_backtranslate,
    stats::{stat_incr_num, stat_set_num},
    traffcount::TRAFF_COUNT,
};

use super::pool::{POOL, Session, StreamKeepalive};

const TUNNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) enum OpenTunnelError {
    RemoteRejected(anyhow::Error),
    Transport(anyhow::Error),
}

pub async fn open_conn(
    ctx: &AnyCtx<Config>,
    protocol: &str,
    dest_addr: &str,
) -> anyhow::Result<Box<dyn sillad::Pipe>> {
    let dest_addr = if let Ok(sock_addr) = SocketAddr::from_str(dest_addr)
        && let IpAddr::V4(v4) = sock_addr.ip()
        && let Some(orig) = fake_dns_backtranslate(ctx, v4)
    {
        format!("{orig}:{}", sock_addr.port())
    } else {
        dest_addr.to_string()
    };

    // Whitelisted (China/LAN) passthrough bypasses the tunnel with a direct
    // connection. Only valid for TCP: `connect_addrs` opens a TCP socket, so
    // UDP to a whitelisted host falls through to the tunnel.
    if protocol == "tcp"
        && let Some((dest_host, dest_port)) = dest_addr.rsplit_once(":")
        && whitelist_host(ctx, dest_host)
    {
        let addrs: Vec<SocketAddr> = if let Ok(port) = dest_port.parse::<u16>()
            && needs_direct_china_resolution(ctx, dest_host)
        {
            crate::china::resolve_via_alidns(dest_host, port).await?
        } else {
            tokio::net::lookup_host(&dest_addr).await?.collect()
        };
        tracing::debug!(
            dest_addr = debug(dest_addr),
            "passing through whitelisted address"
        );
        return Ok(Box::new(crate::bound_dialer::connect_addrs(&addrs).await?));
    }

    let cmd = RichTunnelCommand {
        protocol: protocol.to_string(),
        host: dest_addr,
    };
    open_tunneled(ctx, &cmd, false).await
}

// Only VPN DNS can use the alternate OPEN. The exit acknowledges a numeric
// UDP/53 stream before receiving the first DNS packet. SOCKS, TCP and spoofed
// DNS do not enter this path.
pub(crate) async fn open_vpn_dns(
    ctx: &AnyCtx<Config>,
    resolver: SocketAddr,
) -> anyhow::Result<Box<dyn sillad::Pipe>> {
    if !cfg!(windows)
        || !crate::bound_dialer::binding_active()
        || !resolver.is_ipv4()
        || resolver.port() != 53
    {
        return open_conn(ctx, "udp", &resolver.to_string()).await;
    }
    let cmd = RichTunnelCommand {
        protocol: "udp".into(),
        host: resolver.to_string(),
    };
    open_tunneled(ctx, &cmd, true).await
}

fn dns_grace(session: &Session) -> Duration {
    // Two jitter-adjusted round trips. Leave cold and high-latency links
    // enough time for an ordinary reply without speculating on every lookup.
    let ms = session.quality_score_ms().unwrap_or(500.0);
    Duration::from_secs_f64((2.0 * ms).clamp(500.0, 2000.0) / 1000.0)
}

pub(super) async fn open_tunneled(
    ctx: &AnyCtx<Config>,
    cmd: &RichTunnelCommand,
    vpn_dns: bool,
) -> anyhow::Result<Box<dyn sillad::Pipe>> {
    let pool = ctx.get(POOL);
    let mut session = pool.notify.wait_until(|| pool.select(None, true)).await;

    for attempt in 0..2 {
        let result = if vpn_dns && attempt == 0 {
            let primary = open_tunnel_on_session(ctx, &session, cmd);
            tokio::pin!(primary);
            match tokio::time::timeout(dns_grace(&session), &mut primary).await {
                Ok(response) => response,
                Err(_) => {
                    if let Some(other) = pool.dns_alternate(&session, Instant::now()) {
                        return finish_dns_open(ctx, cmd, &session, primary, other).await;
                    }
                    primary.await
                }
            }
        } else {
            open_tunnel_on_session(ctx, &session, cmd).await
        };
        match result {
            Ok(conn) => return Ok(wrap_stream(ctx, session, conn)),
            Err(OpenTunnelError::RemoteRejected(err)) => return Err(err),
            Err(OpenTunnelError::Transport(err)) => {
                let (dead_id, dead_bridge, died) =
                    (session.id, session.bridge_addr, !session.mux.is_alive());
                // If the selected session died mid-open, transparently fail over once.
                if attempt == 0
                    && died
                    && let Some(fallback) = pool.select(Some(dead_id), false)
                {
                    tracing::debug!(
                        failed_session_id = dead_id, fallback_session_id = fallback.id,
                        protocol = %cmd.protocol, host = %cmd.host, err = %format_args!("{err:#}"),
                        "retrying tunnel open on another healthy session"
                    );
                    session = fallback;
                    continue;
                }
                tracing::warn!(
                    session_id = dead_id, bridge = %dead_bridge,
                    protocol = %cmd.protocol, host = %cmd.host, err = %format_args!("{err:#}"),
                    "tunnel open failed on session"
                );
                return Err(err);
            }
        }
    }
    unreachable!()
}

// Only the winning stream reaches the forwarding loop. Dropping the other
// OPEN releases its pending count and stream without sending any DNS bytes.
async fn finish_dns_open(
    ctx: &AnyCtx<Config>,
    cmd: &RichTunnelCommand,
    session: &Arc<Session>,
    mut primary: impl Future<Output = Result<picomux::Stream, OpenTunnelError>> + Unpin,
    other: Arc<Session>,
) -> anyhow::Result<Box<dyn sillad::Pipe>> {
    tracing::debug!(
        session_id = session.id,
        alternate_id = other.id,
        "VPN DNS open delayed, trying same exit on another session"
    );
    let backup = open_tunnel_on_session(ctx, &other, cmd);
    tokio::pin!(backup);
    let (winner, stream) = tokio::select! {
        biased;
        res = &mut primary => match res {
            Ok(stream) => (session.clone(), stream),
            Err(OpenTunnelError::RemoteRejected(err)) => return Err(err),
            Err(OpenTunnelError::Transport(_)) => (other.clone(), backup.await.map_err(open_error)?),
        },
        res = &mut backup => match res {
            Ok(stream) => (other.clone(), stream),
            Err(_) => (session.clone(), primary.await.map_err(open_error)?),
        },
    };
    tracing::debug!(
        session_id = session.id,
        winner_id = winner.id,
        "VPN DNS open selected"
    );
    Ok(wrap_stream(ctx, winner, stream))
}

fn open_error(err: OpenTunnelError) -> anyhow::Error {
    match err {
        OpenTunnelError::Transport(err) | OpenTunnelError::RemoteRejected(err) => err,
    }
}

pub(super) fn wrap_stream(
    ctx: &AnyCtx<Config>,
    session: Arc<Session>,
    mut conn: picomux::Stream,
) -> Box<dyn sillad::Pipe> {
    session.open_streams.fetch_add(1, Ordering::Relaxed);
    let keepalive = StreamKeepalive(session.clone());
    let accounting = session.accounting.clone();

    let ctx_r = ctx.clone();
    conn.set_on_read(move |n| {
        keepalive.0.accounting.notify_bytes(&ctx_r, n);
        stat_incr_num(&ctx_r, "total_rx_bytes", n as _);
        ctx_r.get(TRAFF_COUNT).write().unwrap().incr(n as _);
    });
    let ctx_w = ctx.clone();
    conn.set_on_write(move |n| {
        accounting.notify_bytes(&ctx_w, n);
        stat_incr_num(&ctx_w, "total_tx_bytes", n as _);
        ctx_w.get(TRAFF_COUNT).write().unwrap().incr(n as _);
    });
    Box::new(conn)
}

async fn open_tunnel_on_session(
    ctx: &AnyCtx<Config>,
    session: &Session,
    cmd: &RichTunnelCommand,
) -> Result<picomux::Stream, OpenTunnelError> {
    open_tunnel_on_session_with_timeout(ctx, session, cmd, TUNNEL_OPEN_TIMEOUT).await
}

pub(super) async fn open_tunnel_on_session_with_timeout(
    ctx: &AnyCtx<Config>,
    session: &Session,
    cmd: &RichTunnelCommand,
    timeout: Duration,
) -> Result<picomux::Stream, OpenTunnelError> {
    session.pending_opens.fetch_add(1, Ordering::Relaxed);
    scopeguard::defer!({
        session.pending_opens.fetch_sub(1, Ordering::Relaxed);
    });

    if let Some(stats) = session.mux.ping_stats() {
        stat_set_num(ctx, "ping", stats.srtt.as_secs_f64());
    }

    let cmd_str = TunnelCommand::Rich(cmd.clone()).to_string();
    let start = Instant::now();
    let (stream, open_response) = async {
        let mut stream = session
            .mux
            .open(cmd_str.as_bytes())
            .await
            .context("could not open stream on session")?;
        let open_response = geph5_misc_rpc::read_prepend_length(&mut stream)
            .await
            .context("could not read tunnel open response")?;
        anyhow::Ok((stream, open_response))
    }
    .timeout(timeout)
    .await
    .ok_or_else(|| {
        session.mux.kill(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "tunnel open timed out",
        ));
        OpenTunnelError::Transport(anyhow::anyhow!("tunnel open timed out after {timeout:?}"))
    })?
    .map_err(OpenTunnelError::Transport)?;

    let resp: RichTunnelResponse = serde_json::from_slice(&open_response)
        .context("could not parse tunnel open response")
        .map_err(OpenTunnelError::Transport)?;
    let open_ms = match resp {
        RichTunnelResponse::Success { open_ms, .. } => open_ms,
        RichTunnelResponse::Fail(error) => {
            tracing::debug!(
                session_id = session.id, bridge = %session.bridge_addr,
                protocol = %cmd.protocol, host = %cmd.host, err = %error,
                "tunnel open rejected by exit"
            );
            return Err(OpenTunnelError::RemoteRejected(anyhow::anyhow!(
                "exit failed to open tunnel: {error}"
            )));
        }
    };
    let total_elapsed = start.elapsed();
    let passive_rtt = match open_ms {
        Some(ms) => total_elapsed.saturating_sub(Duration::from_millis(ms as u64)),
        None => total_elapsed,
    };
    let stats = session.mux.record_rtt(passive_rtt);
    stat_set_num(ctx, "ping", stats.srtt.as_secs_f64());
    tracing::debug!(
        session_id = session.id, bridge = %session.bridge_addr,
        protocol = %cmd.protocol, host = %cmd.host,
        rtt_ms = passive_rtt.as_millis(), remote_ms = open_ms,
        srtt_ms = stats.srtt.as_millis(), jitter_ms = stats.jitter.as_millis(),
        "tunnel opened"
    );
    Ok(stream)
}

/// Whether a whitelisted host must be resolved via AliDNS instead of the system
/// resolver (Chinese domains in full-tunnel VPN mode with `spoof_dns` on).
fn needs_direct_china_resolution(ctx: &AnyCtx<Config>, host: &str) -> bool {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    ctx.init().spoof_dns && crate::bound_dialer::binding_active() && IpAddr::from_str(bare).is_err()
}

fn whitelist_host(ctx: &AnyCtx<Config>, host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if ctx.init().passthrough_china && is_chinese_host(host) {
        return true;
    }
    if ctx.init().allow_lan
        && let Ok(ip) = IpAddr::from_str(host)
    {
        return match ip {
            IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}
