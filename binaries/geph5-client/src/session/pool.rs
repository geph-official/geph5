use anyctx::AnyCtx;
use geph5_misc_rpc::client_control::ConnectedInfo;
use parking_lot::Mutex;
use picomux::PicoMux;
use rand::Rng;
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    Config, bw_accounting::BwAccountant, client::CtxField, early_death::EARLY_DEATHS,
};

// Randomized pool bounds and timers reduce traffic fingerprintability while
// preferred-bridge scale-up avoids fanning load across idle bridges.
const MIN_TARGET_ACTIVE: usize = 6;
const MAX_TARGET_ACTIVE: usize = 10;
const MIN_MAX_TOTAL: usize = 16;
const MAX_MAX_TOTAL: usize = 24;

pub(super) const SCALE_UP_STAGGER_SECS: (u64, u64) = (10, 30);
const SCALE_DOWN_COOLDOWN_SECS: (u64, u64) = (45, 120);
pub(super) const IDLE_THRESHOLD_SECS: (u64, u64) = (120, 240);
pub(super) const ROTATION_INTERVAL_SECS: (u64, u64) = (8 * 60, 12 * 60);
pub(super) const ROTATION_RETRY_SECS: (u64, u64) = (60, 120);
// Avoid assigning a burst of opens to a path whose most recent RTT
// predates a stalled DNS OPEN. Keep the hold shorter than a scale-up interval.
const DNS_STALL_HOLD: Duration = Duration::from_secs(4);
const ACTIVE_DEMAND_WINDOW: Duration = Duration::from_secs(30);
const MIN_QUALITY_SCORE_MS: f64 = 10.0;
const DEFAULT_QUALITY_SCORE_MS: f64 = 100.0;

pub(super) static POOL: CtxField<SessionPool> = |_| SessionPool::new();
pub(super) static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug)]
pub(super) struct PoolLimits {
    pub(super) target_active: usize,
    pub(super) max_total: usize,
    pub(super) allow_rotation: bool,
}

impl PoolLimits {
    pub(super) fn for_config(cfg: &Config) -> Self {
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

/// Live client-to-exit session.
///
/// Graceful draining is driven by `Arc<Session>` ownership: while active, the
/// session sits in `POOL` alongside its cancel-on-drop driver task; each open
/// `picomux::Stream` also captures an `Arc<Session>` in its `on_read` callback.
/// Retiring removes and drops the active entry (cancelling the driver + BW
/// carrier task), leaving `PicoMux` alive until the last open stream drops —
/// at which point `Session::drop` logs drain completion and drops `PicoMux`
/// (aborting `picomux_inner`).
pub(super) struct Session {
    pub(super) id: u64,
    pub(super) ctx: AnyCtx<Config>,
    pub(super) exit_label: String,
    pub(super) bridge_addr: SocketAddr,
    pub(super) connected_info: ConnectedInfo,
    pub(super) connected_at: Instant,
    pub(super) mux: PicoMux,
    pub(super) accounting: Arc<BwAccountant>,
    pub(super) open_streams: AtomicUsize,
    pub(super) pending_opens: AtomicUsize,
    pub(super) retired: AtomicBool,
    pub(super) death_logged: AtomicBool,
}

impl Session {
    pub(super) fn open_streams(&self) -> usize {
        self.open_streams.load(Ordering::Relaxed)
    }

    pub(super) fn quality_score_ms(&self) -> Option<f64> {
        self.mux.ping_stats().map(|s| {
            ((s.srtt + s.jitter.saturating_mul(2)).as_secs_f64() * 1000.0)
                .max(MIN_QUALITY_SCORE_MS)
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let pool = self.ctx.get(POOL);
        pool.live_total.fetch_sub(1, Ordering::AcqRel);
        pool.notify.notify_all();

        if !self.retired.load(Ordering::Acquire) || self.death_logged.swap(true, Ordering::AcqRel) {
            return;
        }
        let lifetime = self.connected_at.elapsed();
        let stats = self.mux.ping_stats();
        let (active, total, active_streams) = pool.counts();
        if self.mux.is_alive() {
            tracing::info!(
                session_id = self.id, reason = "drained", bridge = %self.bridge_addr,
                exit = %self.exit_label, lifetime_s = lifetime.as_secs(),
                srtt_ms = stats.map(|s| s.srtt.as_millis()),
                jitter_ms = stats.map(|s| s.jitter.as_millis()),
                active, draining = total.saturating_sub(active), active_streams,
                "session closed"
            );
            self.ctx.get(EARLY_DEATHS).record_healthy(self.bridge_addr);
        } else {
            tracing::warn!(
                session_id = self.id, reason = "draining", bridge = %self.bridge_addr,
                exit = %self.exit_label, lifetime_s = lifetime.as_secs(),
                srtt_ms = stats.map(|s| s.srtt.as_millis()),
                jitter_ms = stats.map(|s| s.jitter.as_millis()),
                active, draining = total.saturating_sub(active), active_streams,
                "draining session died"
            );
            record_session_health(&self.ctx, self.bridge_addr, lifetime);
        }
    }
}

pub(super) struct StreamKeepalive(pub(super) Arc<Session>);

impl Drop for StreamKeepalive {
    fn drop(&mut self) {
        self.0.open_streams.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) struct ActiveEntry {
    pub(super) session: Arc<Session>,
    pub(super) driver: geph5_rt::Task<()>,
    pub(super) dns_stall_until: Option<Instant>,
}

impl ActiveEntry {
    fn dns_stalled(&self, now: Instant) -> bool {
        self.dns_stall_until.is_some_and(|until| now < until)
    }
}

struct PoolInner {
    entries: Vec<ActiveEntry>,
    accountants: HashMap<[u8; 32], Weak<BwAccountant>>,
    last_open_at: Option<Instant>,
    opens_since_scale_up: usize,
    scale_down_not_before: Instant,
    diversify_not_before: Instant,
}

pub(super) struct SessionPool {
    inner: Mutex<PoolInner>,
    pub(super) live_total: AtomicUsize,
    pub(super) notify: async_event::Event,
}

impl SessionPool {
    fn new() -> Self {
        Self {
            inner: Mutex::new(PoolInner {
                entries: Vec::new(),
                accountants: HashMap::new(),
                last_open_at: None,
                opens_since_scale_up: 0,
                scale_down_not_before: Instant::now(),
                diversify_not_before: Instant::now(),
            }),
            live_total: AtomicUsize::new(0),
            notify: async_event::Event::new(),
        }
    }

    pub(super) fn total_live(&self) -> usize {
        self.live_total.load(Ordering::Acquire)
    }

    pub(super) fn counts(&self) -> (usize, usize, usize) {
        let inner = self.inner.lock();
        let (active, streams) = inner
            .entries
            .iter()
            .filter(|e| e.session.mux.is_alive())
            .fold((0, 0), |(a, s), e| (a + 1, s + e.session.open_streams()));
        (active, self.total_live(), streams)
    }

    pub(super) fn active_count(&self) -> usize {
        self.counts().0
    }

    pub(super) fn accountant_for(&self, exit_pubkey: [u8; 32]) -> Arc<BwAccountant> {
        let mut inner = self.inner.lock();
        inner.accountants.retain(|_, w| w.strong_count() > 0);
        if let Some(existing) = inner.accountants.get(&exit_pubkey).and_then(Weak::upgrade) {
            return existing;
        }
        let fresh = Arc::new(BwAccountant::new());
        inner
            .accountants
            .insert(exit_pubkey, Arc::downgrade(&fresh));
        fresh
    }

    pub(super) fn insert(&self, entry: ActiveEntry, bump_cooldown: bool) {
        let mut inner = self.inner.lock();
        inner.entries.push(entry);
        if bump_cooldown {
            inner.opens_since_scale_up = 0;
            inner.scale_down_not_before =
                Instant::now() + rand_duration_secs(SCALE_DOWN_COOLDOWN_SECS);
        }
        drop(inner);
        self.notify.notify_all();
    }

    pub(super) fn remove_dead(&self, session_id: u64) {
        let mut inner = self.inner.lock();
        if let Some(pos) = inner.entries.iter().position(|e| e.session.id == session_id) {
            let entry = inner.entries.swap_remove(pos);
            // Give a surviving route one normal scale-up interval before
            // trying to restore a second IP after a correlated disconnect.
            if balance_vpn_bridges() {
                inner.diversify_not_before = inner
                    .diversify_not_before
                    .max(Instant::now() + Duration::from_secs(SCALE_UP_STAGGER_SECS.1));
            }
            drop(inner);
            entry.driver.detach();
            self.notify.notify_all();
        }
    }

    pub(super) fn clear_active(&self) {
        let removed = std::mem::take(&mut self.inner.lock().entries);
        drop(removed);
        self.notify.notify_all();
    }

    pub(crate) fn reserve_diversification(&self, current: SocketAddr, now: Instant) -> bool {
        let mut inner = self.inner.lock();
        let mut count = 0;
        for e in &inner.entries {
            if !e.session.mux.is_alive() {
                continue;
            }
            if e.session.connected_info.bridge.map(|addr| addr.ip()) != Some(current.ip()) {
                return false;
            }
            count += 1;
        }
        // Seek diversity on the second session. With multiple survivors,
        // avoid probing a broken route on every expansion.
        if count == 0 || (count > 1 && now < inner.diversify_not_before) {
            return false;
        }
        inner.diversify_not_before = now + Duration::from_secs(2 * SCALE_UP_STAGGER_SECS.1);
        true
    }

    fn retire_index(&self, inner: &mut PoolInner, idx: usize) -> (ActiveEntry, u64, usize) {
        let entry = inner.entries.swap_remove(idx);
        let id = entry.session.id;
        let streams = entry.session.open_streams();
        entry.session.retired.store(true, Ordering::Release);
        (entry, id, streams)
    }

    #[cfg(test)]
    pub(super) fn opens_since_scale_up(&self) -> usize {
        self.inner.lock().opens_since_scale_up
    }

    // A DNS OPEN does not wait for the target to connect. When it stalls, the
    // last completed RTT may be badly out of date. Reserve at most one extra
    // OPEN per affected session per interval, without counting user demand twice.
    pub(super) fn dns_alternate(&self, primary: &Session, now: Instant) -> Option<Arc<Session>> {
        let mut inner = self.inner.lock();
        let index = inner
            .entries
            .iter()
            .position(|e| e.session.id == primary.id)?;
        if inner.entries[index].dns_stalled(now) {
            return None;
        }
        let alternate = inner
            .entries
            .iter()
            .filter(|e| !e.dns_stalled(now))
            .map(|e| &e.session)
            .filter(|s| {
                s.id != primary.id && s.mux.is_alive()
                    // Accountants are shared by sessions authenticated to the
                    // same exit key, never just by city or bridge address.
                    && Arc::ptr_eq(&s.accounting, &primary.accounting)
            })
            .filter_map(|s| {
                Some((
                    session_weight(
                        s.quality_score_ms()?,
                        s.pending_opens.load(Ordering::Relaxed) as f64,
                    ),
                    s,
                ))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, s)| s.clone())?;
        // Keep serving existing streams. A short hold covers a burst of
        // retries even if the alternate wins and cancels the slow sample.
        inner.entries[index].dns_stall_until = Some(now + DNS_STALL_HOLD);
        Some(alternate)
    }

    /// Picks a healthy active session via inverse-square quality weighting
    /// (`weight = 1 / ((srtt + 2 * jitter) * (1 + 0.25 * pending_opens))^2`).
    pub(super) fn select(
        &self,
        exclude_id: Option<u64>,
        record_activity: bool,
    ) -> Option<Arc<Session>> {
        let mut inner = self.inner.lock();
        let mut wake_scaler = false;
        if record_activity {
            inner.last_open_at = Some(Instant::now());
            inner.opens_since_scale_up = inner.opens_since_scale_up.saturating_add(1);
            let live_active = inner.entries.iter().filter(|e| e.session.mux.is_alive());
            let (cnt, streams) =
                live_active.fold((0, 0), |(c, s), e| (c + 1, s + e.session.open_streams()));
            if cnt < MAX_TARGET_ACTIVE && (inner.opens_since_scale_up == 2 || streams >= cnt) {
                wake_scaler = true;
            }
        }

        let now = Instant::now();
        let mut candidates: Vec<&ActiveEntry> = inner
            .entries
            .iter()
            .filter(|e| e.session.mux.is_alive() && Some(e.session.id) != exclude_id)
            .collect();
        if candidates.is_empty() {
            drop(inner);
            if wake_scaler {
                self.notify.notify_all();
            }
            return None;
        }

        // Never strand a caller if the last healthy alternative disappears.
        if candidates.iter().any(|e| !e.dns_stalled(now)) {
            candidates.retain(|e| !e.dns_stalled(now));
        }

        let mut known: Vec<f64> = candidates
            .iter()
            .filter_map(|e| e.session.quality_score_ms())
            .collect();
        let median = median_f64(&mut known).unwrap_or(DEFAULT_QUALITY_SCORE_MS);
        let weights: Vec<f64> = candidates
            .iter()
            .map(|e| {
                let s = &e.session;
                let base = s.quality_score_ms().unwrap_or(median);
                session_weight(base, s.pending_opens.load(Ordering::Relaxed) as f64)
            })
            .collect();
        let chosen = candidates[weighted_pick_index(&weights, rand::rng().random::<f64>())]
            .session
            .clone();
        drop(inner);

        if wake_scaler {
            self.notify.notify_all();
        }
        Some(chosen)
    }

    /// Returns `Some(preferred_bridge)` when demand warrants scaling up.
    pub(super) fn scale_up_target(&self, limits: PoolLimits) -> Option<Option<SocketAddr>> {
        if self.total_live() >= limits.max_total {
            return None;
        }
        let inner = self.inner.lock();
        let now = Instant::now();
        let (mut active, mut streams, mut newest) = (0usize, 0usize, None::<&Arc<Session>>);
        for e in &inner.entries {
            if e.session.mux.is_alive() {
                active += 1;
                streams += e.session.open_streams();
                if newest.is_none_or(|cur| e.session.connected_at >= cur.connected_at) {
                    newest = Some(&e.session);
                }
            }
        }
        if active == 0 || active >= limits.target_active {
            return None;
        }
        let has_demand = (inner.opens_since_scale_up >= 2
            && inner
                .last_open_at
                .is_some_and(|t| now.saturating_duration_since(t) < ACTIVE_DEMAND_WINDOW))
            || streams > active;
        if !has_demand {
            return None;
        }
        // Use the first session as a reference to find another bridge. After
        // that, avoid cloning the last (possibly slower) bridge at every step.
        // The dialer still checks current route membership and early deaths.
        if active >= 2
            && balance_vpn_bridges()
            && let Some(best) = best_measured_bridge(
                inner
                    .entries
                    .iter()
                    .filter(|e| !e.dns_stalled(now))
                    .map(|e| e.session.as_ref()),
            )
        {
            return Some(Some(best));
        }
        Some(newest.map(|s| s.bridge_addr))
    }

    pub(super) fn time_until_scale_down_eligible(&self, idle_threshold: Duration) -> Duration {
        let inner = self.inner.lock();
        let now = Instant::now();
        let idle_at = inner
            .last_open_at
            .map(|t| t + idle_threshold)
            .unwrap_or(now);
        idle_at
            .max(inner.scale_down_not_before)
            .saturating_duration_since(now)
    }

    /// Retires one active session (never `exclude_id`) on rotation: prefers a
    /// latency outlier (>1.5x median), else fewest live streams (oldest tie-break).
    pub(super) fn retire_for_rotation(&self, exclude_id: u64) -> Option<(u64, usize)> {
        let mut inner = self.inner.lock();
        let mut candidates: Vec<usize> = inner
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.session.mux.is_alive() && e.session.id != exclude_id)
            .map(|(i, _)| i)
            .collect();
        if candidates.is_empty() {
            return None;
        }
        if balance_vpn_bridges() {
            // Count the replacement as well. Do not rotate out the only
            // remaining session on a second IP to keep a redundant one.
            let mut counts = HashMap::new();
            for e in &inner.entries {
                if e.session.mux.is_alive()
                    && let Some(addr) = e.session.connected_info.bridge
                {
                    *counts.entry(addr.ip()).or_insert(0usize) += 1;
                }
            }
            let redundant = |i: &usize| {
                inner.entries[*i]
                    .session
                    .connected_info
                    .bridge
                    .is_some_and(|addr| counts.get(&addr.ip()).copied().unwrap_or(0) > 1)
            };
            if counts.len() > 1 && candidates.iter().any(redundant) {
                candidates.retain(redundant);
            }
        }
        let mut scores: Vec<f64> = candidates
            .iter()
            .filter_map(|&i| inner.entries[i].session.quality_score_ms())
            .collect();
        let outlier = median_f64(&mut scores).and_then(|med| {
            candidates
                .iter()
                .filter_map(|&i| {
                    inner.entries[i]
                        .session
                        .quality_score_ms()
                        .map(|s| (i, s))
                })
                .filter(|(_, score)| *score > med * 1.5)
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
                .map(|(i, _)| i)
        });
        let victim = outlier.unwrap_or_else(|| {
            candidates
                .into_iter()
                .min_by_key(|&i| {
                    let s = &inner.entries[i].session;
                    (s.open_streams(), s.connected_at, s.id)
                })
                .unwrap()
        });
        let (entry, id, streams) = self.retire_index(&mut inner, victim);
        drop(inner);
        drop(entry);
        self.notify.notify_all();
        Some((id, streams))
    }

    /// Retires one active session when idle (down to 1 active), preferring
    /// fewest live streams (oldest tie-break).
    pub(super) fn retire_for_scale_down(&self, idle_threshold: Duration) -> Option<(u64, usize)> {
        let mut inner = self.inner.lock();
        let now = Instant::now();
        let active: Vec<usize> = inner
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.session.mux.is_alive())
            .map(|(i, _)| i)
            .collect();
        if active.len() <= 1 {
            return None;
        }
        let active_streams: usize = active
            .iter()
            .map(|&i| inner.entries[i].session.open_streams())
            .sum();
        let is_idle = inner
            .last_open_at
            .is_none_or(|t| now.saturating_duration_since(t) >= idle_threshold)
            && active_streams <= active.len();
        if !is_idle {
            return None;
        }
        let victim = active.into_iter().min_by_key(|&i| {
            let s = &inner.entries[i].session;
            (s.open_streams(), s.connected_at, s.id)
        })?;
        let (entry, id, streams) = self.retire_index(&mut inner, victim);
        inner.scale_down_not_before = now + rand_duration_secs(SCALE_DOWN_COOLDOWN_SECS);
        drop(inner);
        drop(entry);
        self.notify.notify_all();
        Some((id, streams))
    }
}

pub(crate) fn connected_infos(ctx: &AnyCtx<Config>) -> Vec<ConnectedInfo> {
    ctx.get(POOL)
        .inner
        .lock()
        .entries
        .iter()
        .filter(|e| e.session.mux.is_alive())
        .map(|e| e.session.connected_info.clone())
        .collect()
}

pub(crate) fn has_connected_sessions(ctx: &AnyCtx<Config>) -> bool {
    ctx.get(POOL)
        .inner
        .lock()
        .entries
        .iter()
        .any(|e| e.session.mux.is_alive())
}

pub(super) fn record_session_health(ctx: &AnyCtx<Config>, addr: SocketAddr, lifetime: Duration) {
    if lifetime >= Duration::from_secs(5 * 60) {
        ctx.get(EARLY_DEATHS).record_healthy(addr);
    } else {
        ctx.get(EARLY_DEATHS).record(addr, lifetime);
    }
}

pub(super) fn rand_duration_secs((min_s, max_s): (u64, u64)) -> Duration {
    Duration::from_secs_f64(rand::rng().random_range(min_s as f64..=max_s as f64))
}

fn median_f64(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let mid = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) * 0.5
    })
}

fn balance_vpn_bridges() -> bool {
    cfg!(windows) && crate::bound_dialer::binding_active()
}

pub(super) fn best_measured_bridge<'a>(
    sessions: impl Iterator<Item = &'a Session>,
) -> Option<SocketAddr> {
    // A bridge IP can fail as a group. Discount duplicate paths during
    // expansion, but keep latency and queue depth dominant for actual opens.
    let mut counts = HashMap::new();
    let candidates: Vec<_> = sessions
        .filter(|s| s.mux.is_alive() && s.connected_info.bridge.is_some())
        .inspect(|s| *counts.entry(s.bridge_addr.ip()).or_insert(0usize) += 1)
        .collect();
    candidates
        .into_iter()
        .filter_map(|s| {
            let quality = s.quality_score_ms()?;
            Some((
                session_weight(quality, s.pending_opens.load(Ordering::Relaxed) as f64)
                    / counts[&s.bridge_addr.ip()] as f64,
                s.bridge_addr,
            ))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, addr)| addr)
}

pub(super) fn session_weight(base_ms: f64, pending_opens: f64) -> f64 {
    let cost = base_ms.max(MIN_QUALITY_SCORE_MS) * (1.0 + 0.25 * pending_opens);
    1.0 / (cost * cost)
}

pub(super) fn weighted_pick_index(weights: &[f64], unit_sample: f64) -> usize {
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
