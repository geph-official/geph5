use anyctx::AnyCtx;
use anyhow::Context;
use bytes::Bytes;
use clone_macro::clone;
use ed25519_dalek::VerifyingKey;
use geph5_misc_rpc::{
    client_control::ConnectedInfo,
    exit::{ClientCryptHello, ClientExitCryptPipe, ClientHello, ExitHello, ExitHelloInner},
    read_prepend_length,
    tunnel_command::{RichTunnelCommand, RichTunnelResponse, TunnelCommand},
    write_prepend_length,
};

use geph5_rt::TimeoutExt;
use parking_lot::Mutex;
use picomux::{LivenessConfig, PicoMux, PingStats};
use rand::Rng;
use sillad::{EitherPipe, Pipe, dialer::Dialer as _};
use std::{
    collections::HashMap,
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use stdcode::StdcodeSerializeExt;

use crate::{
    auth::{IS_PLUS, get_connect_token},
    bw_accounting::{BwAccountant, bw_accounting_client_loop},
    china::is_chinese_host,
    client::CtxField,
    early_death::EARLY_DEATHS,
    get_dialer::{get_dialer, get_dialer_preferring},
    spoof_dns::fake_dns_backtranslate,
    stats::{stat_incr_num, stat_set_num},
    traffcount::TRAFF_COUNT,
};

use super::Config;

const MIN_TARGET_ACTIVE: usize = 6;
const MAX_TARGET_ACTIVE: usize = 10;
const MIN_MAX_TOTAL: usize = 16;
const MAX_MAX_TOTAL: usize = 24;

const SCALE_UP_STAGGER_SECS: (u64, u64) = (10, 30);
const SCALE_DOWN_COOLDOWN_SECS: (u64, u64) = (45, 120);
const IDLE_THRESHOLD_SECS: (u64, u64) = (120, 240);
const ROTATION_INTERVAL_SECS: (u64, u64) = (8 * 60, 12 * 60);
const ROTATION_RETRY_SECS: (u64, u64) = (60, 120);
const ACTIVE_DEMAND_WINDOW: Duration = Duration::from_secs(30);
const TUNNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const MIN_QUALITY_SCORE_MS: f64 = 10.0;
const DEFAULT_QUALITY_SCORE_MS: f64 = 100.0;

static SESSION_POOL: CtxField<SessionPool> = |_| SessionPool::new();
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug)]
struct PoolLimits {
    target_active: usize,
    max_total: usize,
    allow_rotation: bool,
}

impl PoolLimits {
    fn for_config(cfg: &Config) -> Self {
        if cfg.diagnostic_route.is_some() {
            return Self {
                target_active: 1,
                max_total: 1,
                allow_rotation: false,
            };
        }
        let mut rng = rand::rng();
        let target_active = rng.random_range(MIN_TARGET_ACTIVE..=MAX_TARGET_ACTIVE);
        let max_total = rng
            .random_range(MIN_MAX_TOTAL..=MAX_MAX_TOTAL)
            .max(target_active + 4);
        Self {
            target_active,
            max_total,
            allow_rotation: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionState {
    Active,
    Draining,
}

struct SessionUseCounter {
    live_uses: AtomicUsize,
    zero_notify: async_event::Event,
}

impl SessionUseCounter {
    fn new() -> Self {
        Self {
            live_uses: AtomicUsize::new(0),
            zero_notify: async_event::Event::new(),
        }
    }

    fn count(&self) -> usize {
        self.live_uses.load(Ordering::Acquire)
    }

    fn acquire(self: &Arc<Self>) -> SessionUseGuard {
        self.live_uses.fetch_add(1, Ordering::AcqRel);
        SessionUseGuard(self.clone())
    }

    async fn wait_for_zero(&self) {
        self.zero_notify
            .wait_until(|| (self.count() == 0).then_some(()))
            .await;
    }
}

struct SessionUseGuard(Arc<SessionUseCounter>);

impl Drop for SessionUseGuard {
    fn drop(&mut self) {
        if self.0.live_uses.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.zero_notify.notify_all();
        }
    }
}

/// Wraps a `picomux::Stream` so dropping the returned pipe automatically
/// decrements the parent session's active-stream counter for graceful draining.
struct TrackedPipe {
    inner: picomux::Stream,
    _guard: SessionUseGuard,
}

impl AsyncRead for TrackedPipe {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for TrackedPipe {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl Pipe for TrackedPipe {
    fn protocol(&self) -> &str {
        self.inner.protocol()
    }

    fn remote_addr(&self) -> Option<&str> {
        self.inner.remote_addr()
    }

    fn shared_secret(&self) -> Option<&[u8]> {
        self.inner.shared_secret()
    }
}

#[derive(Default)]
struct LatencyTracker {
    stats: Option<PingStats>,
    last_mux_ping_seq: u64,
}

impl LatencyTracker {
    fn sync_mux_ping(&mut self, mux: &PicoMux) {
        if let Some(mux_stats) = mux.ping_stats()
            && mux_stats.seq != self.last_mux_ping_seq
        {
            self.last_mux_ping_seq = mux_stats.seq;
            PingStats::record(&mut self.stats, mux_stats.last);
        }
    }

    fn record_sample(&mut self, sample: Duration) -> PingStats {
        PingStats::record(&mut self.stats, sample);
        self.stats.expect("stats initialized by record")
    }
}

struct ConnectedSession {
    id: u64,
    exit_pubkey: [u8; 32],
    exit_label: String,
    bridge_addr: SocketAddr,
    connected_info: ConnectedInfo,
    connected_at: Instant,
    mux: Arc<PicoMux>,
    accounting: Arc<BwAccountant>,
    uses: Arc<SessionUseCounter>,
    pending_opens: AtomicUsize,
    latency: Mutex<LatencyTracker>,
    state: Mutex<SessionState>,
    retire_notify: async_event::Event,
}

impl ConnectedSession {
    fn is_active(&self) -> bool {
        *self.state.lock() == SessionState::Active && self.mux.is_alive()
    }

    fn is_draining(&self) -> bool {
        *self.state.lock() == SessionState::Draining
    }

    fn retire(&self) {
        let mut state = self.state.lock();
        if *state != SessionState::Draining {
            *state = SessionState::Draining;
            drop(state);
            self.retire_notify.notify_all();
        }
    }

    fn record_rtt(&self, sample: Duration) -> PingStats {
        let mut tracker = self.latency.lock();
        tracker.sync_mux_ping(&self.mux);
        tracker.record_sample(sample)
    }

    fn latency_stats(&self) -> Option<PingStats> {
        let mut tracker = self.latency.lock();
        tracker.sync_mux_ping(&self.mux);
        tracker.stats
    }

    fn quality_score_ms(&self) -> Option<f64> {
        self.latency_stats().map(|stats| {
            let combined = stats.srtt + stats.jitter.saturating_mul(2);
            (combined.as_secs_f64() * 1000.0).max(MIN_QUALITY_SCORE_MS)
        })
    }
}

#[derive(Default)]
struct PoolInner {
    sessions: Vec<Arc<ConnectedSession>>,
    accountants: HashMap<[u8; 32], Arc<BwAccountant>>,
    last_open_at: Option<Instant>,
    opens_since_scale_up: usize,
}

struct PoolSnapshot {
    active_count: usize,
    total_count: usize,
    active_streams_on_active: usize,
    draining_streams: usize,
    last_open_at: Option<Instant>,
    opens_since_scale_up: usize,
    preferred_bridge: Option<SocketAddr>,
}

struct SessionPool {
    inner: Mutex<PoolInner>,
    /// Incremented and notified whenever sessions are added, retired, or removed.
    state_version: AtomicU64,
    state_notify: async_event::Event,
    /// Incremented and notified whenever a new client connection is requested.
    activity_version: AtomicU64,
    activity_notify: async_event::Event,
}

impl SessionPool {
    fn new() -> Self {
        Self {
            inner: Mutex::new(PoolInner::default()),
            state_version: AtomicU64::new(0),
            state_notify: async_event::Event::new(),
            activity_version: AtomicU64::new(0),
            activity_notify: async_event::Event::new(),
        }
    }

    fn state_version(&self) -> u64 {
        self.state_version.load(Ordering::Acquire)
    }

    fn activity_version(&self) -> u64 {
        self.activity_version.load(Ordering::Acquire)
    }

    fn notify_state(&self) {
        self.state_version.fetch_add(1, Ordering::Release);
        self.state_notify.notify_all();
    }

    fn notify_activity(&self) {
        self.activity_version.fetch_add(1, Ordering::Release);
        self.activity_notify.notify_all();
    }

    async fn wait_state_change(&self, seen: u64) {
        self.state_notify
            .wait_until(|| (self.state_version() != seen).then_some(()))
            .await;
    }

    async fn wait_activity_change(&self, seen: u64) {
        self.activity_notify
            .wait_until(|| (self.activity_version() != seen).then_some(()))
            .await;
    }

    fn accountant_for(&self, exit_pubkey: [u8; 32]) -> Arc<BwAccountant> {
        self.inner
            .lock()
            .accountants
            .entry(exit_pubkey)
            .or_insert_with(|| Arc::new(BwAccountant::new()))
            .clone()
    }

    fn insert(&self, session: Arc<ConnectedSession>) {
        self.inner.lock().sessions.push(session);
        self.notify_state();
    }

    fn remove(&self, session_id: u64) {
        let mut inner = self.inner.lock();
        inner.sessions.retain(|s| s.id != session_id);
        let live_exits: Vec<[u8; 32]> = inner.sessions.iter().map(|s| s.exit_pubkey).collect();
        inner
            .accountants
            .retain(|pubkey, _| live_exits.contains(pubkey));
        drop(inner);
        self.notify_state();
    }

    fn reset_scale_up_opens(&self) {
        self.inner.lock().opens_since_scale_up = 0;
    }

    fn snapshot(&self) -> PoolSnapshot {
        let inner = self.inner.lock();
        let mut active_count = 0;
        let mut active_streams_on_active = 0;
        let mut draining_streams = 0;
        let mut newest_active: Option<&Arc<ConnectedSession>> = None;

        for s in &inner.sessions {
            let uses = s.uses.count();
            if s.is_active() {
                active_count += 1;
                active_streams_on_active += uses;
                if newest_active.is_none_or(|cur| s.connected_at >= cur.connected_at) {
                    newest_active = Some(s);
                }
            } else {
                draining_streams += uses;
            }
        }

        PoolSnapshot {
            active_count,
            total_count: inner.sessions.len(),
            active_streams_on_active,
            draining_streams,
            last_open_at: inner.last_open_at,
            opens_since_scale_up: inner.opens_since_scale_up,
            preferred_bridge: newest_active.map(|s| s.bridge_addr),
        }
    }

    /// Picks an active session using inverse-square quality weighting
    /// (`weight = 1 / cost^2`, where `cost = (srtt + 2 * jitter) * (1 + 0.25 * pending_opens)`),
    /// atomically acquiring a `SessionUseGuard` under the pool lock so a concurrent
    /// `retire` cannot close the session before the stream is tracked.
    fn select_session(
        &self,
        exclude_id: Option<u64>,
        record_activity: bool,
    ) -> Option<(Arc<ConnectedSession>, SessionUseGuard)> {
        let mut inner = self.inner.lock();
        if record_activity {
            inner.last_open_at = Some(Instant::now());
            inner.opens_since_scale_up = inner.opens_since_scale_up.saturating_add(1);
        }

        let candidates: Vec<&Arc<ConnectedSession>> = inner
            .sessions
            .iter()
            .filter(|s| s.is_active() && Some(s.id) != exclude_id)
            .collect();

        if candidates.is_empty() {
            drop(inner);
            if record_activity {
                self.notify_activity();
            }
            return None;
        }

        let mut known_scores: Vec<f64> = candidates
            .iter()
            .filter_map(|s| s.quality_score_ms())
            .collect();
        let median_ms = median_f64(&mut known_scores).unwrap_or(DEFAULT_QUALITY_SCORE_MS);

        let weights: Vec<f64> = candidates
            .iter()
            .map(|s| {
                let base_ms = s.quality_score_ms().unwrap_or(median_ms);
                let pending = s.pending_opens.load(Ordering::Relaxed) as f64;
                session_weight(base_ms, pending)
            })
            .collect();

        let chosen_idx = weighted_pick_index(&weights, rand::rng().random::<f64>());
        let chosen = candidates[chosen_idx].clone();
        let guard = chosen.uses.acquire();
        drop(inner);

        if record_activity {
            self.notify_activity();
        }
        Some((chosen, guard))
    }

    /// Retires one `Active` session (never `exclude_id`) to `Draining` on periodic
    /// rotation: prefers a clear latency outlier (>1.5x median score), otherwise
    /// retires the active session with the fewest live streams (tie-breaking by oldest).
    fn retire_for_rotation(&self, exclude_id: u64) -> Option<(u64, usize)> {
        let inner = self.inner.lock();
        let candidates: Vec<&Arc<ConnectedSession>> = inner
            .sessions
            .iter()
            .filter(|s| s.is_active() && s.id != exclude_id)
            .collect();
        if candidates.is_empty() {
            return None;
        }

        let mut scores: Vec<f64> = candidates
            .iter()
            .filter_map(|s| s.quality_score_ms())
            .collect();
        let median_ms = median_f64(&mut scores);

        let outlier = median_ms.and_then(|med| {
            candidates
                .iter()
                .filter_map(|s| s.quality_score_ms().map(|score| (*s, score)))
                .filter(|(_, score)| *score > med * 1.5)
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
                .map(|(s, _)| s)
        });

        let victim = outlier.unwrap_or_else(|| {
            candidates
                .iter()
                .copied()
                .min_by_key(|s| (s.uses.count(), s.connected_at, s.id))
                .expect("candidates non-empty")
        });

        victim.retire();
        let retired_id = victim.id;
        let remaining_streams = victim.uses.count();
        drop(inner);
        self.notify_state();
        Some((retired_id, remaining_streams))
    }

    /// Retires one `Active` session to `Draining` when scaling down while idle.
    /// Picks the session with the fewest live uses (tie-breaking by oldest) so
    /// 0-stream sessions close immediately while sessions with active streams
    /// finish uninterrupted.
    fn retire_for_scale_down(&self) -> Option<(u64, usize)> {
        let inner = self.inner.lock();
        let active: Vec<&Arc<ConnectedSession>> =
            inner.sessions.iter().filter(|s| s.is_active()).collect();
        if active.len() <= 1 {
            return None;
        }
        let victim = active
            .into_iter()
            .min_by_key(|s| (s.uses.count(), s.connected_at, s.id))?;
        victim.retire();
        let retired_id = victim.id;
        let remaining_streams = victim.uses.count();
        drop(inner);
        self.notify_state();
        Some((retired_id, remaining_streams))
    }

    /// Chooses one carrier session per distinct exit pubkey currently in the pool
    /// for the single `!bw-accounting-2` stream. Prefers keeping an existing
    /// `Active` carrier, otherwise picks the oldest `Active` session, and falls
    /// back to a `Draining` session only if no `Active` session exists for that exit.
    fn desired_bw_carriers(
        &self,
        current_carriers: &HashMap<[u8; 32], u64>,
    ) -> HashMap<[u8; 32], Arc<ConnectedSession>> {
        let inner = self.inner.lock();
        let mut by_exit: HashMap<[u8; 32], Vec<&Arc<ConnectedSession>>> = HashMap::new();
        for s in &inner.sessions {
            if s.mux.is_alive() {
                by_exit.entry(s.exit_pubkey).or_default().push(s);
            }
        }

        let mut desired = HashMap::with_capacity(by_exit.len());
        for (exit_pubkey, sessions) in by_exit {
            let current_id = current_carriers.get(&exit_pubkey).copied();
            if let Some(existing) = current_id.and_then(|id| {
                sessions
                    .iter()
                    .copied()
                    .find(|s| s.id == id && s.is_active())
            }) {
                desired.insert(exit_pubkey, existing.clone());
                continue;
            }
            if let Some(active) = sessions
                .iter()
                .copied()
                .filter(|s| s.is_active())
                .min_by_key(|s| (s.connected_at, s.id))
            {
                desired.insert(exit_pubkey, active.clone());
            } else if let Some(existing) = current_id.and_then(|id| {
                sessions.iter().copied().find(|s| s.id == id)
            }) {
                desired.insert(exit_pubkey, existing.clone());
            } else if let Some(draining) = sessions
                .into_iter()
                .min_by_key(|s| (s.connected_at, s.id))
            {
                desired.insert(exit_pubkey, draining.clone());
            }
        }
        desired
    }

    fn connected_infos(&self) -> Vec<ConnectedInfo> {
        let inner = self.inner.lock();
        let active: Vec<ConnectedInfo> = inner
            .sessions
            .iter()
            .filter(|s| s.is_active())
            .map(|s| s.connected_info.clone())
            .collect();
        if !active.is_empty() {
            return active;
        }
        inner
            .sessions
            .iter()
            .filter(|s| s.mux.is_alive())
            .map(|s| s.connected_info.clone())
            .collect()
    }

    fn has_connected(&self) -> bool {
        self.inner.lock().sessions.iter().any(|s| s.mux.is_alive())
    }
}

pub(crate) fn connected_infos(ctx: &AnyCtx<Config>) -> Vec<ConnectedInfo> {
    ctx.get(SESSION_POOL).connected_infos()
}

pub(crate) fn has_connected_sessions(ctx: &AnyCtx<Config>) -> bool {
    ctx.get(SESSION_POOL).has_connected()
}

fn median_f64(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) * 0.5)
    }
}

fn session_weight(base_ms: f64, pending_opens: f64) -> f64 {
    let cost = base_ms.max(MIN_QUALITY_SCORE_MS) * (1.0 + 0.25 * pending_opens);
    1.0 / (cost * cost)
}

fn weighted_pick_index(weights: &[f64], unit_sample: f64) -> usize {
    debug_assert!(!weights.is_empty());
    let total: f64 = weights.iter().copied().sum();
    if !total.is_finite() || total <= 0.0 {
        return 0;
    }
    let mut target = unit_sample.clamp(0.0, 1.0 - f64::EPSILON) * total;
    for (idx, &w) in weights.iter().enumerate() {
        target -= w;
        if target < 0.0 {
            return idx;
        }
    }
    weights.len() - 1
}

fn bridge_addr_for_session(
    remote_addr: Option<SocketAddr>,
    exit: &geph5_broker_protocol::ExitDescriptor,
) -> Option<SocketAddr> {
    remote_addr.filter(|remote_addr| remote_addr.ip() != exit.c2e_listen.ip())
}

fn exit_log_label(exit: &geph5_broker_protocol::ExitDescriptor) -> String {
    let exit_ip = exit.b2e_listen.ip();
    if exit.city.is_empty() {
        exit_ip.to_string()
    } else {
        format!("{}/{exit_ip}", exit.city)
    }
}

pub async fn open_conn(
    ctx: &AnyCtx<Config>,
    protocol: &str,
    dest_addr: &str,
) -> anyhow::Result<Box<dyn sillad::Pipe>> {
    Ok(open_conn_with_addr(ctx, protocol, dest_addr).await?.0)
}

/// Open a connection and return its resolved destination, which SOCKS UDP
/// uses to encode the source address in replies.
pub(crate) async fn open_conn_with_addr(
    ctx: &AnyCtx<Config>,
    protocol: &str,
    dest_addr: &str,
) -> anyhow::Result<(Box<dyn sillad::Pipe>, SocketAddr)> {
    let dest_addr = if let Ok(sock_addr) = SocketAddr::from_str(dest_addr) {
        if let IpAddr::V4(v4) = sock_addr.ip() {
            if let Some(orig) = fake_dns_backtranslate(ctx, v4) {
                format!("{orig}:{}", sock_addr.port())
            } else {
                dest_addr.to_string()
            }
        } else {
            dest_addr.to_string()
        }
    } else {
        dest_addr.to_string()
    };

    // Whitelisted (China/LAN) passthrough bypasses the tunnel with a direct
    // connection. It is only valid for TCP: `connect_addrs` opens a TCP socket,
    // so routing a UDP flow here would frame datagrams into a byte stream the
    // peer never understands. UDP to a whitelisted host falls through to the
    // tunnel instead.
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
        let conn = crate::bound_dialer::connect_addrs(&addrs).await?;
        let remote = conn
            .remote_addr()
            .context("direct connection has no peer address")?
            .parse()?;
        return Ok((Box::new(conn), remote));
    }

    let cmd = RichTunnelCommand {
        protocol: protocol.to_string(),
        host: dest_addr.to_string(),
    };

    let (session, guard) = wait_for_session(ctx).await;
    match open_tunnel_on_session(ctx, &session, &cmd).await {
        Ok((conn, resolved_addr)) => Ok((wrap_stream(ctx, &session, conn, guard), resolved_addr)),
        Err(OpenTunnelError::RemoteRejected(err)) => Err(err),
        Err(OpenTunnelError::Transport(err)) => {
            let dead_session_id = session.id;
            let session_died = !session.mux.is_alive();
            drop(guard);

            // If the selected session died right as we opened on it, transparently
            // fail over once to another healthy active session if one exists.
            if session_died
                && let Some((fallback, fallback_guard)) = ctx
                    .get(SESSION_POOL)
                    .select_session(Some(dead_session_id), false)
            {
                tracing::debug!(
                    failed_session_id = dead_session_id,
                    fallback_session_id = fallback.id,
                    protocol,
                    host = %dest_addr,
                    err = %format_args!("{err:#}"),
                    "retrying tunnel open on another healthy session"
                );
                match open_tunnel_on_session(ctx, &fallback, &cmd).await {
                    Ok((conn, resolved_addr)) => {
                        return Ok((
                            wrap_stream(ctx, &fallback, conn, fallback_guard),
                            resolved_addr,
                        ));
                    }
                    Err(OpenTunnelError::RemoteRejected(retry_err)) => return Err(retry_err),
                    Err(OpenTunnelError::Transport(retry_err)) => {
                        tracing::warn!(
                            session_id = fallback.id,
                            bridge = %fallback.bridge_addr,
                            protocol,
                            host = %dest_addr,
                            err = %format_args!("{retry_err:#}"),
                            "tunnel open failed on fallback session"
                        );
                        return Err(retry_err);
                    }
                }
            }

            tracing::warn!(
                session_id = dead_session_id,
                bridge = %session.bridge_addr,
                protocol,
                host = %dest_addr,
                err = %format_args!("{err:#}"),
                "tunnel open failed on session"
            );
            Err(err)
        }
    }
}

enum OpenTunnelError {
    RemoteRejected(anyhow::Error),
    Transport(anyhow::Error),
}

fn wrap_stream(
    ctx: &AnyCtx<Config>,
    session: &Arc<ConnectedSession>,
    mut conn: picomux::Stream,
    guard: SessionUseGuard,
) -> Box<dyn sillad::Pipe> {
    let ctx = ctx.clone();
    let accounting = session.accounting.clone();
    conn.set_on_read(clone!([ctx, accounting], move |n| {
        accounting.notify_bytes(&ctx, n);
        stat_incr_num(&ctx, "total_rx_bytes", n as _);
        ctx.get(TRAFF_COUNT).write().unwrap().incr(n as _);
    }));
    conn.set_on_write(clone!([ctx, accounting], move |n| {
        accounting.notify_bytes(&ctx, n);
        stat_incr_num(&ctx, "total_tx_bytes", n as _);
        ctx.get(TRAFF_COUNT).write().unwrap().incr(n as _);
    }));
    Box::new(TrackedPipe {
        inner: conn,
        _guard: guard,
    })
}

async fn wait_for_session(ctx: &AnyCtx<Config>) -> (Arc<ConnectedSession>, SessionUseGuard) {
    let pool = ctx.get(SESSION_POOL);
    pool.state_notify
        .wait_until(|| pool.select_session(None, true))
        .await
}

async fn open_tunnel_on_session(
    ctx: &AnyCtx<Config>,
    session: &Arc<ConnectedSession>,
    cmd: &RichTunnelCommand,
) -> Result<(picomux::Stream, SocketAddr), OpenTunnelError> {
    open_tunnel_on_session_with_timeout(ctx, session, cmd, TUNNEL_OPEN_TIMEOUT).await
}

async fn open_tunnel_on_session_with_timeout(
    ctx: &AnyCtx<Config>,
    session: &Arc<ConnectedSession>,
    cmd: &RichTunnelCommand,
    timeout: Duration,
) -> Result<(picomux::Stream, SocketAddr), OpenTunnelError> {
    session.pending_opens.fetch_add(1, Ordering::Relaxed);
    scopeguard::defer!({
        session.pending_opens.fetch_sub(1, Ordering::Relaxed);
    });

    if let Some(stats) = session.latency_stats() {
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
    let (open_ms, resolved_addr) = match resp {
        RichTunnelResponse::Success {
            open_ms,
            resolved_addr,
        } => (open_ms, resolved_addr),
        RichTunnelResponse::Fail(error) => {
            tracing::debug!(
                session_id = session.id,
                bridge = %session.bridge_addr,
                protocol = %cmd.protocol,
                host = %cmd.host,
                err = %error,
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
    let stats = session.record_rtt(passive_rtt);
    stat_set_num(ctx, "ping", stats.srtt.as_secs_f64());
    tracing::debug!(
        session_id = session.id,
        bridge = %session.bridge_addr,
        protocol = %cmd.protocol,
        host = %cmd.host,
        rtt_ms = passive_rtt.as_millis(),
        remote_ms = open_ms,
        srtt_ms = stats.srtt.as_millis(),
        jitter_ms = stats.jitter.as_millis(),
        "tunnel opened"
    );
    Ok((stream, resolved_addr))
}

fn rand_duration_secs((min_s, max_s): (u64, u64)) -> Duration {
    Duration::from_secs_f64(rand::rng().random_range(min_s as f64..=max_s as f64))
}

#[tracing::instrument(skip_all)]
pub async fn run_session(ctx: AnyCtx<Config>) -> Infallible {
    let limits = PoolLimits::for_config(ctx.init());
    tracing::info!(
        target_active = limits.target_active,
        max_total = limits.max_total,
        allow_rotation = limits.allow_rotation,
        "(re)starting session manager"
    );

    // Owned tasks: automatically aborted if `run_session` is cancelled.
    let _refresh = geph5_rt::spawn({
        let ctx = ctx.clone();
        async move {
            loop {
                let sleep_secs = rand::rng().random_range(1200..3600);
                tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
                let _ = get_dialer(&ctx).await;
            }
        }
    });

    let _bw_coordinator = geph5_rt::spawn(run_bw_accounting_coordinator(ctx.clone()));

    let pool = ctx.get(SESSION_POOL);
    let mut session_tasks = tokio::task::JoinSet::new();
    let mut consecutive_failures = 0.0f64;

    let idle_threshold = rand_duration_secs(IDLE_THRESHOLD_SECS);
    let now = Instant::now();
    let mut next_scale_up_at = now + rand_duration_secs(SCALE_UP_STAGGER_SECS);
    let mut next_scale_down_at = now + rand_duration_secs(SCALE_DOWN_COOLDOWN_SECS);
    let mut next_rotation_at = now + rand_duration_secs(ROTATION_INTERVAL_SECS);

    loop {
        while session_tasks.try_join_next().is_some() {}

        let now = Instant::now();
        let seen_state = pool.state_version();
        let seen_activity = pool.activity_version();
        let snap = pool.snapshot();

        // Priority 1: Bootstrap whenever there are 0 active sessions (always allowed,
        // even if draining sessions occupy up to max_total).
        if snap.active_count == 0 {
            let timeout = dial_timeout(consecutive_failures);
            match establish_session(&ctx, None, timeout).await {
                Ok(established) => {
                    consecutive_failures = 0.0;
                    let session = established.session;
                    pool.insert(session.clone());
                    pool.reset_scale_up_opens();
                    log_session_connected(pool, &session, "bootstrap", "full_race", &established.timings);
                    session_tasks.spawn(drive_session(ctx.clone(), session));
                    let after = Instant::now();
                    next_scale_up_at = after + rand_duration_secs(SCALE_UP_STAGGER_SECS);
                    next_scale_down_at = after + rand_duration_secs(SCALE_DOWN_COOLDOWN_SECS);
                    next_rotation_at = after + rand_duration_secs(ROTATION_INTERVAL_SECS);
                }
                Err(err) => {
                    let wait = dial_backoff(consecutive_failures);
                    consecutive_failures += 1.0;
                    tracing::warn!(
                        wait_ms = wait.as_millis(),
                        err = %format_args!("{err:#}"),
                        "bootstrap session failed"
                    );
                    tokio::time::sleep(wait).await;
                }
            }
            continue;
        }

        // Priority 2: Continual graceful rotation via fresh full race (make-before-break).
        if limits.allow_rotation && now >= next_rotation_at {
            if snap.total_count < limits.max_total {
                let timeout = dial_timeout(consecutive_failures);
                match establish_session(&ctx, None, timeout).await {
                    Ok(established) => {
                        consecutive_failures = 0.0;
                        let session = established.session;
                        let new_id = session.id;
                        pool.insert(session.clone());
                        let retired = pool.retire_for_rotation(new_id);
                        log_session_connected(
                            pool,
                            &session,
                            "rotation",
                            "full_race",
                            &established.timings,
                        );
                        if let Some((retired_id, retired_streams)) = retired {
                            let after = pool.snapshot();
                            tracing::info!(
                                session_id = retired_id,
                                replaced_by = new_id,
                                reason = "rotation",
                                streams = retired_streams,
                                active = after.active_count,
                                draining = after.total_count.saturating_sub(after.active_count),
                                active_streams = after.active_streams_on_active,
                                draining_streams = after.draining_streams,
                                "session retired to draining"
                            );
                        }
                        session_tasks.spawn(drive_session(ctx.clone(), session));
                        next_rotation_at = Instant::now() + rand_duration_secs(ROTATION_INTERVAL_SECS);
                    }
                    Err(err) => {
                        consecutive_failures += 1.0;
                        tracing::warn!(
                            err = %format_args!("{err:#}"),
                            "rotation dial failed, keeping existing sessions"
                        );
                        next_rotation_at = Instant::now() + rand_duration_secs(ROTATION_RETRY_SECS);
                    }
                }
            } else {
                tracing::debug!(
                    total = snap.total_count,
                    max_total = limits.max_total,
                    active = snap.active_count,
                    draining = snap.total_count.saturating_sub(snap.active_count),
                    active_streams = snap.active_streams_on_active,
                    draining_streams = snap.draining_streams,
                    "skipping rotation while draining sessions remain at cap"
                );
                next_rotation_at = Instant::now() + rand_duration_secs(ROTATION_INTERVAL_SECS);
            }
            continue;
        }

        // Priority 3: Gradual activity-driven scale-up, preferring the newest
        // healthy active bridge before falling back to a full race.
        let has_active_demand = (snap.opens_since_scale_up >= 2
            && snap
                .last_open_at
                .is_some_and(|t| now.saturating_duration_since(t) < ACTIVE_DEMAND_WINDOW))
            || snap.active_streams_on_active > snap.active_count;

        if snap.active_count < limits.target_active
            && snap.total_count < limits.max_total
            && has_active_demand
            && now >= next_scale_up_at
        {
            let timeout = dial_timeout(consecutive_failures);
            let mode = if snap.preferred_bridge.is_some() {
                "preferred"
            } else {
                "full_race"
            };
            match establish_session(&ctx, snap.preferred_bridge, timeout).await {
                Ok(established) => {
                    consecutive_failures = 0.0;
                    let session = established.session;
                    pool.insert(session.clone());
                    pool.reset_scale_up_opens();
                    log_session_connected(pool, &session, "scale_up", mode, &established.timings);
                    session_tasks.spawn(drive_session(ctx.clone(), session));
                    let after = Instant::now();
                    next_scale_up_at = after + rand_duration_secs(SCALE_UP_STAGGER_SECS);
                    next_scale_down_at = after + rand_duration_secs(SCALE_DOWN_COOLDOWN_SECS);
                }
                Err(err) => {
                    let backoff = dial_backoff(consecutive_failures);
                    consecutive_failures += 1.0;
                    tracing::warn!(
                        backoff_ms = backoff.as_millis(),
                        err = %format_args!("{err:#}"),
                        "scale-up session failed"
                    );
                    next_scale_up_at =
                        Instant::now() + backoff.max(rand_duration_secs(SCALE_UP_STAGGER_SECS));
                }
            }
            continue;
        }

        // Priority 4: Gradual idle scale-down (sets excess active sessions to
        // Draining without interrupting any open streams).
        let is_idle = snap
            .last_open_at
            .is_none_or(|t| now.saturating_duration_since(t) >= idle_threshold)
            && snap.active_streams_on_active <= snap.active_count;

        if snap.active_count > 1 && is_idle && now >= next_scale_down_at {
            if let Some((retired_id, retired_streams)) = pool.retire_for_scale_down() {
                let after = pool.snapshot();
                tracing::debug!(
                    session_id = retired_id,
                    reason = "scale_down",
                    streams = retired_streams,
                    active = after.active_count,
                    draining = after.total_count.saturating_sub(after.active_count),
                    active_streams = after.active_streams_on_active,
                    draining_streams = after.draining_streams,
                    "session retired to draining"
                );
            }
            next_scale_down_at = Instant::now() + rand_duration_secs(SCALE_DOWN_COOLDOWN_SECS);
            continue;
        }

        // Compute the earliest next deadline and wait reactively.
        let mut next_wake = if limits.allow_rotation {
            next_rotation_at
        } else {
            now + Duration::from_secs(3600)
        };
        if snap.active_count < limits.target_active
            && snap.total_count < limits.max_total
            && has_active_demand
        {
            next_wake = next_wake.min(next_scale_up_at);
        }
        if snap.active_count > 1 {
            let idle_ready_at = snap
                .last_open_at
                .map(|t| t + idle_threshold)
                .unwrap_or(now);
            next_wake = next_wake.min(next_scale_down_at.max(idle_ready_at));
        }

        tokio::select! {
            _ = tokio::time::sleep_until(next_wake.into()) => {}
            _ = pool.wait_state_change(seen_state) => {}
            _ = pool.wait_activity_change(seen_activity) => {}
            Some(_) = session_tasks.join_next(), if !session_tasks.is_empty() => {}
        }
    }
}

fn dial_backoff(failures: f64) -> Duration {
    Duration::from_secs_f64((rand::rng().random_range(0.0..0.1) * failures.exp2()).min(120.0))
}

fn dial_timeout(failures: f64) -> Duration {
    Duration::from_secs_f64((rand::rng().random_range(30.0..60.0) * failures.exp2()).min(120.0))
}

struct EstablishTimings {
    dial_ms: u128,
    auth_ms: u128,
    level: Option<geph5_broker_protocol::AccountLevel>,
}

struct EstablishedSession {
    session: Arc<ConnectedSession>,
    timings: EstablishTimings,
}

fn log_session_connected(
    pool: &SessionPool,
    session: &ConnectedSession,
    reason: &'static str,
    mode: &'static str,
    timings: &EstablishTimings,
) {
    let snap = pool.snapshot();
    tracing::info!(
        session_id = session.id,
        reason,
        mode,
        protocol = %session.connected_info.protocol,
        bridge = %session.bridge_addr,
        exit = %session.exit_label,
        level = ?timings.level,
        dial_ms = timings.dial_ms,
        auth_ms = timings.auth_ms,
        active = snap.active_count,
        draining = snap.total_count.saturating_sub(snap.active_count),
        active_streams = snap.active_streams_on_active,
        draining_streams = snap.draining_streams,
        "session connected"
    );
}

async fn establish_session(
    ctx: &AnyCtx<Config>,
    preferred_addr: Option<SocketAddr>,
    timeout_time: Duration,
) -> anyhow::Result<EstablishedSession> {
    let (authed_pipe, pubkey, exit, addr, connected_at, timings) = async {
        // Ensure we have valid connect credentials before fetching/dialing a
        // route so we don't spam connections to the exit while auth is still
        // minting a new epoch token.
        let (level, credentials) = session_credentials(ctx).await?;
        let (pubkey, exit, raw_dialer) = get_dialer_preferring(ctx, preferred_addr).await?;
        let dial_start = Instant::now();
        let raw_pipe = raw_dialer.dial().await.context("could not dial")?;
        let dial_ms = dial_start.elapsed().as_millis();
        let connected_at = Instant::now();
        let addr: SocketAddr = raw_pipe
            .remote_addr()
            .context("dialed pipe has no remote address")?
            .parse()
            .context("invalid remote socket address")?;

        let auth_start = Instant::now();
        let authed_pipe = client_auth(credentials, raw_pipe, pubkey)
            .await
            .inspect_err(|err| {
                if err.downcast_ref::<std::io::Error>().is_some() {
                    ctx.get(EARLY_DEATHS).record(addr, connected_at.elapsed());
                }
            })
            .context("could not client auth")?;
        let auth_ms = auth_start.elapsed().as_millis();

        anyhow::Ok((
            authed_pipe,
            pubkey,
            exit,
            addr,
            connected_at,
            EstablishTimings {
                dial_ms,
                auth_ms,
                level,
            },
        ))
    }
    .timeout(timeout_time)
    .await
    .context("overall dial/mux/auth timeout")??;

    let connected_info = ConnectedInfo {
        protocol: authed_pipe.protocol().to_string(),
        exit: exit.clone(),
        bridge: bridge_addr_for_session(Some(addr), &exit),
    };
    let mux = start_mux(authed_pipe);

    // Register session metadata before exposing the session to the pool.
    mux.open(&serde_json::to_vec(&ctx.init().sess_metadata)?)
        .await
        .inspect_err(|_| ctx.get(EARLY_DEATHS).record(addr, connected_at.elapsed()))?;

    let exit_pubkey = pubkey.to_bytes();
    let accounting = ctx.get(SESSION_POOL).accountant_for(exit_pubkey);
    let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);

    let session = Arc::new(ConnectedSession {
        id,
        exit_pubkey,
        exit_label: exit_log_label(&exit),
        bridge_addr: addr,
        connected_info,
        connected_at,
        mux,
        accounting,
        uses: Arc::new(SessionUseCounter::new()),
        pending_opens: AtomicUsize::new(0),
        latency: Mutex::new(LatencyTracker::default()),
        state: Mutex::new(SessionState::Active),
        retire_notify: async_event::Event::new(),
    });
    Ok(EstablishedSession { session, timings })
}

async fn wait_until_drained(session: &ConnectedSession) {
    session
        .retire_notify
        .wait_until(|| session.is_draining().then_some(()))
        .await;
    session.uses.wait_for_zero().await;
}

async fn drive_session(ctx: AnyCtx<Config>, session: Arc<ConnectedSession>) {
    let pool = ctx.get(SESSION_POOL);
    let death_err = tokio::select! {
        res = session.mux.wait_until_dead() => Some(res.err()),
        _ = wait_until_drained(&session) => None,
    };

    pool.remove(session.id);

    let after = pool.snapshot();
    let lifetime = session.connected_at.elapsed();
    let stats = session.latency_stats();
    let srtt_ms = stats.map(|s| s.srtt.as_millis());
    let jitter_ms = stats.map(|s| s.jitter.as_millis());

    match death_err {
        None => {
            tracing::info!(
                session_id = session.id,
                reason = "drained",
                bridge = %session.bridge_addr,
                exit = %session.exit_label,
                lifetime_s = lifetime.as_secs(),
                srtt_ms,
                jitter_ms,
                active = after.active_count,
                draining = after.total_count.saturating_sub(after.active_count),
                active_streams = after.active_streams_on_active,
                draining_streams = after.draining_streams,
                "session closed"
            );
            ctx.get(EARLY_DEATHS).record_healthy(session.bridge_addr);
        }
        Some(err) => {
            let err_msg = err
                .map(|e| format!("{e:#}"))
                .unwrap_or_else(|| "mux closed".to_string());
            tracing::warn!(
                session_id = session.id,
                bridge = %session.bridge_addr,
                exit = %session.exit_label,
                lifetime_s = lifetime.as_secs(),
                srtt_ms,
                jitter_ms,
                streams = session.uses.count(),
                active = after.active_count,
                draining = after.total_count.saturating_sub(after.active_count),
                active_streams = after.active_streams_on_active,
                draining_streams = after.draining_streams,
                err = %err_msg,
                "session died"
            );
            if lifetime >= Duration::from_secs(5 * 60) {
                ctx.get(EARLY_DEATHS).record_healthy(session.bridge_addr);
            } else if !session.mux.is_alive() {
                ctx.get(EARLY_DEATHS).record(session.bridge_addr, lifetime);
            }
        }
    }
}

/// Maintains at most one `!bw-accounting-2` stream per distinct exit pubkey,
/// migrating it smoothly whenever its carrier session starts draining or dies.
async fn run_bw_accounting_coordinator(ctx: AnyCtx<Config>) {
    let pool = ctx.get(SESSION_POOL);
    let mut carriers: HashMap<[u8; 32], (u64, geph5_rt::Task<()>)> = HashMap::new();

    loop {
        let seen_state = pool.state_version();

        if !ctx.get(IS_PLUS).load(Ordering::SeqCst) {
            carriers.clear();
            tokio::select! {
                _ = pool.wait_state_change(seen_state) => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            continue;
        }

        let current_ids: HashMap<[u8; 32], u64> =
            carriers.iter().map(|(&k, &(id, _))| (k, id)).collect();
        let desired = pool.desired_bw_carriers(&current_ids);

        // Cancel carriers whose exit disappeared or whose session changed (e.g.
        // migrated off a draining session).
        carriers.retain(|exit_pubkey, (carrier_id, _)| {
            desired
                .get(exit_pubkey)
                .is_some_and(|session| session.id == *carrier_id)
        });

        for (exit_pubkey, session) in desired {
            if carriers.contains_key(&exit_pubkey) {
                continue;
            }
            let session_id = session.id;
            let ctx_clone = ctx.clone();
            let task = geph5_rt::spawn(async move {
                loop {
                    match session.mux.open(b"!bw-accounting-2").await {
                        Ok(stream) => {
                            if let Err(err) = bw_accounting_client_loop(
                                ctx_clone.clone(),
                                stream,
                                session.accounting.clone(),
                            )
                            .await
                            {
                                tracing::warn!(
                                    session_id,
                                    err = %format_args!("{err:#}"),
                                    "bw accounting stream ended"
                                );
                            }
                        }
                        Err(err) => {
                            tracing::debug!(
                                session_id,
                                err = %format_args!("{err:#}"),
                                "failed to open bw accounting stream on carrier"
                            );
                        }
                    }
                    if !session.mux.is_alive() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            });
            carriers.insert(exit_pubkey, (session_id, task));
        }

        tokio::select! {
            _ = pool.wait_state_change(seen_state) => {}
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

/// Whether a whitelisted host must be resolved via AliDNS instead of the system
/// resolver. Only Chinese *domains* (the LAN arm of `whitelist_host` only ever
/// matches IP literals, which need no resolution), and only in full-tunnel VPN
/// mode with `spoof_dns` on — where the system resolver's sole reachable
/// upstream is our own fake-DNS responder, so `lookup_host` would return a
/// fake-pool address and the direct dial would blackhole.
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
    // Callers pass IPv6 literals bracketed (e.g. "[fd00::5]"); strip the
    // brackets so `IpAddr::from_str` below can parse them. Without this the
    // allow_lan IPv6 arms were unreachable and IPv6 LAN traffic was tunneled.
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if ctx.init().passthrough_china && is_chinese_host(host) {
        return true;
    }
    // Let local/LAN addresses bypass the tunnel and connect directly, unless the
    // user opted into a strict full tunnel.
    if ctx.init().allow_lan
        && let Ok(ip) = IpAddr::from_str(host)
    {
        return match ip {
            IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
            // IPv6 private ranges: loopback (::1), unique-local (fc00::/7),
            // link-local (fe80::/10).
            IpAddr::V6(v6) => {
                v6.is_loopback() || is_unique_local(v6) || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

/// IPv6 unique-local address (fc00::/7). `Ipv6Addr::is_unique_local` is unstable,
/// so check the prefix directly.
fn is_unique_local(addr: std::net::Ipv6Addr) -> bool {
    (addr.segments()[0] & 0xfe00) == 0xfc00
}

fn start_mux(authed_pipe: impl Pipe) -> Arc<PicoMux> {
    let (read, write) = tokio::io::split(authed_pipe);
    let mut mux = PicoMux::new(read, write);
    mux.set_liveness(LivenessConfig {
        ping_interval: Duration::from_secs(rand::rng().random_range(120..=180)),
        timeout: Duration::from_secs(30),
    });
    mux.set_debloat(true);
    Arc::new(mux)
}

async fn session_credentials(
    ctx: &AnyCtx<Config>,
) -> anyhow::Result<(Option<geph5_broker_protocol::AccountLevel>, Bytes)> {
    Ok(if ctx.init().broker.is_none() {
        (None, Bytes::new())
    } else {
        let (level, token, sig) = get_connect_token(ctx)
            .await
            .context("cannot get connect token")?;
        (Some(level), (level, token, sig).stdcode().into())
    })
}

async fn client_auth(
    credentials: Bytes,
    mut pipe: impl Pipe,
    pubkey: VerifyingKey,
) -> anyhow::Result<impl Pipe> {
    let server = pipe.remote_addr().unwrap_or("").to_string();

    match pipe.shared_secret().map(|s| s.to_owned()) {
        Some(ss) => {
            tracing::trace!(server, "using shared secret for authentication");
            let challenge = rand::random();
            let client_hello = ClientHello {
                credentials,
                crypt_hello: ClientCryptHello::SharedSecretChallenge(challenge),
            };
            write_prepend_length(&client_hello.stdcode(), &mut pipe).await?;

            let mac = blake3::keyed_hash(&challenge, &ss);
            let exit_response: ExitHello =
                stdcode::deserialize(&read_prepend_length(&mut pipe).await?)
                    .context("cannot deserialize exit hello")?;
            match exit_response.inner {
                ExitHelloInner::SharedSecretResponse(response_mac) => {
                    if mac == response_mac {
                        tracing::trace!(server, "authentication successful with shared secret");
                        Ok(EitherPipe::Left(pipe))
                    } else {
                        anyhow::bail!("authentication failed with shared secret");
                    }
                }
                _ => anyhow::bail!("unexpected response from server"),
            }
        }
        None => {
            tracing::trace!(server, "requiring full authentication");
            let my_esk = x25519_dalek::EphemeralSecret::random();
            let client_hello = ClientHello {
                credentials,
                crypt_hello: ClientCryptHello::X25519((&my_esk).into()),
            };
            write_prepend_length(&client_hello.stdcode(), &mut pipe).await?;
            tracing::trace!(server, "wrote client hello");
            let exit_hello: ExitHello =
                stdcode::deserialize(&read_prepend_length(&mut pipe).await?)
                    .context("could not deserialize exit hello")?;
            tracing::trace!(server, "received exit hello");
            // verify the exit hello
            let signed_value = (&client_hello, &exit_hello.inner).stdcode();
            pubkey
                .verify_strict(&signed_value, &exit_hello.signature)
                .context("exit hello failed validation")?;
            match exit_hello.inner {
                ExitHelloInner::Reject(reason) => {
                    anyhow::bail!("exit rejected our authentication attempt: {reason}")
                }
                ExitHelloInner::SharedSecretResponse(_) => {
                    anyhow::bail!(
                        "exit sent a shared-secret response to our full authentication request"
                    )
                }
                ExitHelloInner::X25519(their_epk) => {
                    let shared_secret = my_esk.diffie_hellman(&their_epk);
                    let read_key = blake3::derive_key("e2c", shared_secret.as_bytes());
                    let write_key = blake3::derive_key("c2e", shared_secret.as_bytes());
                    Ok(EitherPipe::Right(ClientExitCryptPipe::new(
                        pipe, read_key, write_key,
                    )))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geph5_broker_protocol::ExitDescriptor;
    use isocountry::CountryCode;
    use std::net::{Ipv4Addr, SocketAddr};

    #[tokio::test]
    async fn tunnel_open_retains_the_existing_exit_response_address() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let ctx = AnyCtx::new(
            serde_json::from_value::<Config>(serde_json::json!({
                "exit_constraint": "auto", "dry_run": true, "cache": ":memory:"
            }))
            .unwrap(),
        );
        let (session, peer_mux) = dummy_session(1, [3; 32], Instant::now());
        ctx.get(SESSION_POOL).insert(session.clone());
        let resolved: SocketAddr = "1.1.1.1:123".parse().unwrap();
        let server = tokio::spawn(async move {
            let mut stream = peer_mux.accept().await.unwrap();
            let cmd: RichTunnelCommand = serde_json::from_slice(stream.metadata()).unwrap();
            assert_eq!(cmd.protocol, "udp");
            assert_eq!(cmd.host, "example.com:123");
            write_prepend_length(
                &serde_json::to_vec(&RichTunnelResponse::Success {
                    resolved_addr: resolved,
                    open_ms: None,
                })
                .unwrap(),
                &mut stream,
            )
            .await
            .unwrap();
            let mut bytes = [0; 4];
            stream.read_exact(&mut bytes).await.unwrap();
            assert_eq!(&bytes, b"ping");
            stream.write_all(b"pong").await.unwrap();
            assert!(stream.read_u8().await.is_err());
        });
        let (mut stream, actual) = open_conn_with_addr(&ctx, "udp", "example.com:123")
            .await
            .unwrap();
        assert_eq!(actual, resolved);
        assert_eq!(session.uses.count(), 1);
        stream.write_all(b"ping").await.unwrap();
        let mut bytes = [0; 4];
        stream.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"pong");
        drop(stream);
        assert_eq!(session.uses.count(), 0);
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }

    fn sample_exit() -> ExitDescriptor {
        ExitDescriptor {
            c2e_listen: SocketAddr::from((Ipv4Addr::new(198, 51, 100, 10), 443)),
            b2e_listen: SocketAddr::from((Ipv4Addr::new(198, 51, 100, 10), 8443)),
            country: CountryCode::USA,
            city: "Test".to_string(),
            load: 0.0,
            expiry: 0,
        }
    }

    fn dummy_session(
        id: u64,
        exit_pubkey: [u8; 32],
        connected_at: Instant,
    ) -> (Arc<ConnectedSession>, PicoMux) {
        let (a_write, b_read) = tokio::io::duplex(64);
        let (b_write, a_read) = tokio::io::duplex(64);
        let mux = Arc::new(PicoMux::new(a_read, a_write));
        let peer_mux = PicoMux::new(b_read, b_write);
        let exit = sample_exit();
        let addr = SocketAddr::from((Ipv4Addr::new(203, 0, 113, id as u8), 443));
        let session = Arc::new(ConnectedSession {
            id,
            exit_pubkey,
            exit_label: exit_log_label(&exit),
            bridge_addr: addr,
            connected_info: ConnectedInfo {
                protocol: "test".into(),
                exit,
                bridge: Some(addr),
            },
            connected_at,
            mux,
            accounting: Arc::new(BwAccountant::new()),
            uses: Arc::new(SessionUseCounter::new()),
            pending_opens: AtomicUsize::new(0),
            latency: Mutex::new(LatencyTracker::default()),
            state: Mutex::new(SessionState::Active),
            retire_notify: async_event::Event::new(),
        });
        (session, peer_mux)
    }

    #[test]
    fn direct_session_does_not_report_bridge() {
        let exit = sample_exit();
        let direct_addr = SocketAddr::from((Ipv4Addr::new(198, 51, 100, 10), 443));
        assert_eq!(bridge_addr_for_session(Some(direct_addr), &exit), None);
    }

    #[test]
    fn bridged_session_reports_bridge() {
        let exit = sample_exit();
        let bridge_addr = SocketAddr::from((Ipv4Addr::new(203, 0, 113, 7), 9000));
        assert_eq!(
            bridge_addr_for_session(Some(bridge_addr), &exit),
            Some(bridge_addr)
        );
    }

    #[test]
    fn missing_remote_addr_does_not_report_bridge() {
        let exit = sample_exit();
        assert_eq!(bridge_addr_for_session(None, &exit), None);
    }

    #[test]
    fn exit_log_label_uses_city_and_ip() {
        let exit = sample_exit();
        assert_eq!(exit_log_label(&exit), "Test/198.51.100.10");
    }

    #[test]
    fn exit_log_label_falls_back_to_ip_when_city_missing() {
        let mut exit = sample_exit();
        exit.city.clear();
        assert_eq!(exit_log_label(&exit), "198.51.100.10");
    }

    #[test]
    fn inverse_square_weights_favor_faster_routes_without_starving_peers() {
        let fast = session_weight(80.0, 0.0);
        let close = session_weight(95.0, 0.0);
        let slow = session_weight(250.0, 0.0);

        // Near-equal sessions get comparable weights (~1.4x ratio).
        assert!(fast / close < 1.5);
        // A ~3x slower route gets ~10x less weight.
        assert!(fast / slow > 9.0);
        // Scale invariance: 2x faster is always 4x weight regardless of baseline RTT.
        assert!((session_weight(20.0, 0.0) / session_weight(40.0, 0.0) - 4.0).abs() < 1e-9);
        assert!((session_weight(150.0, 0.0) / session_weight(300.0, 0.0) - 4.0).abs() < 1e-9);
    }

    #[test]
    fn weighted_pick_index_respects_cumulative_weights() {
        let weights = [1.0, 3.0, 6.0];
        assert_eq!(weighted_pick_index(&weights, 0.0), 0);
        assert_eq!(weighted_pick_index(&weights, 0.09), 0);
        assert_eq!(weighted_pick_index(&weights, 0.11), 1);
        assert_eq!(weighted_pick_index(&weights, 0.39), 1);
        assert_eq!(weighted_pick_index(&weights, 0.41), 2);
        assert_eq!(weighted_pick_index(&weights, 0.9999), 2);
    }

    #[tokio::test]
    async fn draining_session_is_excluded_from_selection_and_waits_for_streams() {
        let pool = SessionPool::new();
        let t0 = Instant::now();
        let (s1, _p1) = dummy_session(1, [1; 32], t0);
        let (s2, _p2) = dummy_session(2, [1; 32], t0 + Duration::from_secs(1));
        pool.insert(s1.clone());
        pool.insert(s2.clone());

        // Hold an open stream guard on s1, then retire s1 to Draining.
        let guard = s1.uses.acquire();
        assert_eq!(pool.retire_for_rotation(2), Some((1, 1)));
        assert!(s1.is_draining());

        // New selections must never pick draining s1.
        for _ in 0..20 {
            let (picked, _g) = pool.select_session(None, false).unwrap();
            assert_eq!(picked.id, 2);
        }

        // wait_until_drained must stay pending while guard is held, then resolve immediately on drop.
        let drain_fut = wait_until_drained(&s1);
        tokio::pin!(drain_fut);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut drain_fut)
                .await
                .is_err()
        );
        drop(guard);
        tokio::time::timeout(Duration::from_millis(100), drain_fut)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn scale_down_prefers_idle_session_and_migrates_bw_carrier() {
        let pool = SessionPool::new();
        let t0 = Instant::now();
        let exit_pk = [9; 32];
        let (s1, _p1) = dummy_session(1, exit_pk, t0);
        let (s2, _p2) = dummy_session(2, exit_pk, t0 + Duration::from_secs(1));
        pool.insert(s1.clone());
        pool.insert(s2.clone());

        // s1 has an active stream; s2 has 0 streams.
        let _active_stream = s1.uses.acquire();
        // Scale down should retire s2 (fewest live uses), leaving s1 active.
        assert_eq!(pool.retire_for_scale_down(), Some((2, 0)));
        assert!(s2.is_draining());
        assert!(s1.is_active());

        // If s2 was the bw carrier, desired_bw_carriers migrates off draining s2 onto active s1.
        let mut current = HashMap::new();
        current.insert(exit_pk, 2);
        let desired = pool.desired_bw_carriers(&current);
        assert_eq!(desired.get(&exit_pk).map(|s| s.id), Some(1));

        // Never scales down below 1 active session.
        assert_eq!(pool.retire_for_scale_down(), None);
    }

    #[tokio::test]
    async fn rotation_retires_latency_outlier_before_older_healthy_sessions() {
        let pool = SessionPool::new();
        let t0 = Instant::now();
        let (s1, _p1) = dummy_session(1, [2; 32], t0);
        let (s2, _p2) = dummy_session(2, [2; 32], t0 + Duration::from_secs(10));
        let (s3, _p3) = dummy_session(3, [2; 32], t0 + Duration::from_secs(20));
        let (s4, _p4) = dummy_session(4, [2; 32], t0 + Duration::from_secs(30));

        // s1 and s2 are fast (50ms), s3 is a slow/jittery outlier (250ms), s4 is newly opened.
        s1.record_rtt(Duration::from_millis(50));
        s2.record_rtt(Duration::from_millis(55));
        s3.record_rtt(Duration::from_millis(250));

        pool.insert(s1.clone());
        pool.insert(s2.clone());
        pool.insert(s3.clone());
        pool.insert(s4.clone());

        // Rotation excludes newly added s4 and should evict slow outlier s3 over older s1.
        assert_eq!(pool.retire_for_rotation(4), Some((3, 0)));
        assert!(s3.is_draining());
        assert!(s1.is_active());
    }

    #[tokio::test]
    async fn rotation_prefers_fewest_streams_when_no_latency_outlier() {
        let pool = SessionPool::new();
        let t0 = Instant::now();
        let (s1, _p1) = dummy_session(1, [2; 32], t0);
        let (s2, _p2) = dummy_session(2, [2; 32], t0 + Duration::from_secs(10));
        let (s3, _p3) = dummy_session(3, [2; 32], t0 + Duration::from_secs(20));

        s1.record_rtt(Duration::from_millis(50));
        s2.record_rtt(Duration::from_millis(55));

        let _g1 = s1.uses.acquire();
        let _g2 = s1.uses.acquire();

        pool.insert(s1.clone());
        pool.insert(s2.clone());
        pool.insert(s3.clone());

        // s1 is older but has 2 streams; s2 has 0 streams and similar RTT -> retire s2.
        assert_eq!(pool.retire_for_rotation(3), Some((2, 0)));
        assert!(s2.is_draining());
        assert!(s1.is_active());
    }

    #[tokio::test]
    async fn open_tunnel_timeout_kills_session_and_triggers_cleanup() {
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "exit_constraint": "auto",
            "dry_run": true,
            "cache": ":memory:"
        }))
        .unwrap();
        let ctx = AnyCtx::new(cfg);
        let pool = ctx.get(SESSION_POOL);

        let (s1, _peer1) = dummy_session(1, [3; 32], Instant::now());
        pool.insert(s1.clone());
        let driver = tokio::spawn(drive_session(ctx.clone(), s1.clone()));

        let cmd = RichTunnelCommand {
            protocol: "tcp".to_string(),
            host: "example.com:443".to_string(),
        };
        // `_peer1` never accepts or responds, simulating a silently blackholed session.
        let res = open_tunnel_on_session_with_timeout(
            &ctx,
            &s1,
            &cmd,
            Duration::from_millis(50),
        )
        .await;
        assert!(matches!(res, Err(OpenTunnelError::Transport(_))));

        // Session must be marked dead synchronously so callers immediately fail over
        // and never select it again.
        assert!(!s1.mux.is_alive());
        assert!(!s1.is_active());
        assert!(pool.select_session(None, false).is_none());

        // `drive_session` must wake up and remove the dead session from the pool.
        tokio::time::timeout(Duration::from_secs(1), driver)
            .await
            .expect("drive_session should exit promptly after kill")
            .unwrap();
        assert_eq!(pool.snapshot().total_count, 0);
    }
}
