mod handshake;
mod pool;
mod tunnel;

#[cfg(test)]
mod tests;

use anyctx::AnyCtx;
use futures_concurrency::future::Race as _;
use rand::Rng;
use std::{
    convert::Infallible,
    net::SocketAddr,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use crate::{
    Config, auth::IS_PLUS, bw_accounting::bw_accounting_client_loop, get_dialer::get_dialer,
};

use self::{
    handshake::{dial_backoff, dial_timeout, establish_session},
    pool::{
        ActiveEntry, IDLE_THRESHOLD_SECS, POOL, PoolLimits, ROTATION_INTERVAL_SECS,
        ROTATION_RETRY_SECS, SCALE_UP_STAGGER_SECS, Session, rand_duration_secs,
        record_session_health,
    },
};

pub(crate) use self::pool::{connected_infos, has_connected_sessions};
pub use self::tunnel::open_conn;
pub(crate) use self::tunnel::open_vpn_dns;

pub(crate) fn reserve_diversification(ctx: &AnyCtx<Config>, current: SocketAddr) -> bool {
    ctx.get(POOL)
        .reserve_diversification(current, std::time::Instant::now())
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

    // Cancelling `run_session` drops all active entries and their driver tasks.
    let _clear_on_drop = scopeguard::guard(ctx.clone(), |ctx| {
        ctx.get(POOL).clear_active();
    });

    let refresh_loop = async {
        loop {
            let sleep_secs = rand::rng().random_range(1200..3600);
            tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
            let _ = get_dialer(&ctx).await;
        }
    };

    (
        bootstrap_loop(ctx.clone()),
        rotation_loop(ctx.clone(), limits),
        scale_up_loop(ctx.clone(), limits),
        scale_down_loop(ctx.clone()),
        refresh_loop,
    )
        .race()
        .await
}

async fn bootstrap_loop(ctx: AnyCtx<Config>) -> Infallible {
    let pool = ctx.get(POOL);
    loop {
        pool.notify
            .wait_until(|| (pool.active_count() == 0).then_some(()))
            .await;
        let mut failures = 0.0f64;
        while pool.active_count() == 0 {
            match establish_and_activate(&ctx, None, dial_timeout(failures), "bootstrap", true).await
            {
                Ok(_) => break,
                Err(err) => {
                    let wait = dial_backoff(failures);
                    failures += 1.0;
                    tracing::warn!(
                        wait_ms = wait.as_millis(),
                        err = %format_args!("{err:#}"),
                        "bootstrap session failed"
                    );
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }
}

async fn rotation_loop(ctx: AnyCtx<Config>, limits: PoolLimits) -> Infallible {
    if !limits.allow_rotation {
        std::future::pending::<()>().await;
    }
    let pool = ctx.get(POOL);
    let mut failures = 0.0f64;
    let mut next_wait = rand_duration_secs(ROTATION_INTERVAL_SECS);
    loop {
        tokio::time::sleep(next_wait).await;
        pool.notify
            .wait_until(|| (pool.active_count() > 0).then_some(()))
            .await;
        if pool.total_live() >= limits.max_total {
            let (active, total, active_streams) = pool.counts();
            tracing::debug!(
                total, max_total = limits.max_total, active,
                draining = total.saturating_sub(active), active_streams,
                "skipping rotation while draining sessions remain at cap"
            );
            next_wait = rand_duration_secs(ROTATION_INTERVAL_SECS);
            continue;
        }
        match establish_and_activate(&ctx, None, dial_timeout(failures), "rotation", false).await {
            Ok(new_id) => {
                failures = 0.0;
                if let Some((retired_id, streams)) = pool.retire_for_rotation(new_id) {
                    let (active, total, active_streams) = pool.counts();
                    tracing::info!(
                        session_id = retired_id, replaced_by = new_id, reason = "rotation",
                        streams, active, draining = total.saturating_sub(active), active_streams,
                        "session retired to draining"
                    );
                }
                next_wait = rand_duration_secs(ROTATION_INTERVAL_SECS);
            }
            Err(err) => {
                failures += 1.0;
                tracing::warn!(
                    err = %format_args!("{err:#}"),
                    "rotation dial failed, keeping existing sessions"
                );
                next_wait = rand_duration_secs(ROTATION_RETRY_SECS);
            }
        }
    }
}

async fn scale_up_loop(ctx: AnyCtx<Config>, limits: PoolLimits) -> Infallible {
    if limits.target_active <= 1 {
        std::future::pending::<()>().await;
    }
    let pool = ctx.get(POOL);
    let mut failures = 0.0f64;
    loop {
        pool.notify
            .wait_until(|| pool.scale_up_target(limits))
            .await;
        tokio::time::sleep(rand_duration_secs(SCALE_UP_STAGGER_SECS)).await;
        let Some(preferred) = pool.scale_up_target(limits) else {
            continue;
        };
        match establish_and_activate(&ctx, preferred, dial_timeout(failures), "scale_up", true)
            .await
        {
            Ok(_) => failures = 0.0,
            Err(err) => {
                let backoff = dial_backoff(failures);
                failures += 1.0;
                tracing::warn!(
                    backoff_ms = backoff.as_millis(),
                    err = %format_args!("{err:#}"),
                    "scale-up session failed"
                );
                tokio::time::sleep(backoff).await;
            }
        }
    }
}

async fn scale_down_loop(ctx: AnyCtx<Config>) -> Infallible {
    let pool = ctx.get(POOL);
    let idle_threshold = rand_duration_secs(IDLE_THRESHOLD_SECS);
    loop {
        pool.notify
            .wait_until(|| (pool.active_count() > 1).then_some(()))
            .await;
        let wait = pool.time_until_scale_down_eligible(idle_threshold);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
            continue;
        }
        if let Some((retired_id, streams)) = pool.retire_for_scale_down(idle_threshold) {
            let (active, total, active_streams) = pool.counts();
            tracing::debug!(
                session_id = retired_id, reason = "scale_down", streams, active,
                draining = total.saturating_sub(active), active_streams,
                "session retired to draining"
            );
        } else {
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    }
}

async fn establish_and_activate(
    ctx: &AnyCtx<Config>,
    preferred_addr: Option<SocketAddr>,
    timeout_time: Duration,
    reason: &'static str,
    bump_cooldown: bool,
) -> anyhow::Result<u64> {
    let mode = if preferred_addr.is_some() {
        "preferred"
    } else {
        "full_race"
    };
    let hs = establish_session(ctx, preferred_addr, timeout_time).await?;
    let session = hs.session;
    let driver = geph5_rt::spawn(drive_active_session(ctx.clone(), session.clone()));

    let pool = ctx.get(POOL);
    pool.insert(
        ActiveEntry {
            session: session.clone(),
            driver,
            dns_stall_until: None,
        },
        bump_cooldown,
    );

    let (active, total, active_streams) = pool.counts();
    tracing::info!(
        session_id = session.id, reason, mode, protocol = %session.connected_info.protocol,
        bridge = %session.bridge_addr, exit = %session.exit_label, level = ?hs.level,
        dial_ms = hs.dial_ms, auth_ms = hs.auth_ms,
        active, draining = total.saturating_sub(active), active_streams,
        "session connected"
    );
    Ok(session.id)
}

/// Drives an active session until its mux dies (or this task is cancelled on
/// retire). Simultaneously competes for the per-exit `!bw-accounting-2` carrier
/// lock so exactly one active session per exit carries accounting, handing off
/// automatically on death or retirement.
async fn drive_active_session(ctx: AnyCtx<Config>, session: Arc<Session>) {
    let bw_fut = async {
        match run_bw_carrier(ctx.clone(), session.clone()).await {}
    };
    let death: anyhow::Result<()> = (session.mux.wait_until_dead(), bw_fut).race().await;

    let pool = ctx.get(POOL);
    pool.remove_dead(session.id);
    if session.death_logged.swap(true, Ordering::AcqRel) {
        return;
    }

    let lifetime = session.connected_at.elapsed();
    let stats = session.mux.ping_stats();
    let (active, total, active_streams) = pool.counts();
    let err_msg = match death {
        Err(e) => format!("{e:#}"),
        Ok(()) => "mux closed".to_string(),
    };
    tracing::warn!(
        session_id = session.id, bridge = %session.bridge_addr, exit = %session.exit_label,
        lifetime_s = lifetime.as_secs(), srtt_ms = stats.map(|s| s.srtt.as_millis()),
        jitter_ms = stats.map(|s| s.jitter.as_millis()), streams = session.open_streams(),
        active, draining = total.saturating_sub(active), active_streams, err = %err_msg,
        "session died"
    );
    if !session.mux.is_alive() || lifetime >= Duration::from_secs(5 * 60) {
        record_session_health(&ctx, session.bridge_addr, lifetime);
    }
}

async fn run_bw_carrier(ctx: AnyCtx<Config>, session: Arc<Session>) -> Infallible {
    let _leader = session.accounting.acquire_carrier().await;
    loop {
        if !ctx.get(IS_PLUS).load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        match session.mux.open(b"!bw-accounting-2").await {
            Ok(stream) => {
                if let Err(err) =
                    bw_accounting_client_loop(ctx.clone(), stream, session.accounting.clone()).await
                {
                    tracing::warn!(
                        session_id = session.id,
                        err = %format_args!("{err:#}"),
                        "bw accounting stream ended"
                    );
                }
            }
            Err(err) => {
                tracing::debug!(
                    session_id = session.id,
                    err = %format_args!("{err:#}"),
                    "failed to open bw accounting stream on carrier"
                );
            }
        }
        if !session.mux.is_alive() {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
