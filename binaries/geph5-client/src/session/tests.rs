use anyctx::AnyCtx;
use geph5_broker_protocol::ExitDescriptor;
use geph5_misc_rpc::{client_control::ConnectedInfo, tunnel_command::RichTunnelCommand};
use geph5_rt::TimeoutExt;
use isocountry::CountryCode;
use picomux::PicoMux;
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{Config, auth::IS_PLUS};

use super::{
    drive_active_session,
    handshake::{bridge_addr_for_session, exit_log_label},
    pool::{ActiveEntry, POOL, Session, session_weight, weighted_pick_index},
    tunnel::{OpenTunnelError, open_tunnel_on_session_with_timeout, wrap_stream},
};

fn test_ctx() -> AnyCtx<Config> {
    let cfg: Config = serde_json::from_value(serde_json::json!({
        "exit_constraint": "auto",
        "dry_run": true,
        "cache": ":memory:"
    }))
    .unwrap();
    AnyCtx::new(cfg)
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
    ctx: &AnyCtx<Config>,
    id: u64,
    exit_pubkey: [u8; 32],
    connected_at: Instant,
) -> (Arc<Session>, PicoMux) {
    let (a_write, b_read) = tokio::io::duplex(64);
    let (b_write, a_read) = tokio::io::duplex(64);
    let mux = PicoMux::new(a_read, a_write);
    let peer_mux = PicoMux::new(b_read, b_write);
    let exit = sample_exit();
    let addr = SocketAddr::from((Ipv4Addr::new(203, 0, 113, id as u8), 443));
    let pool = ctx.get(POOL);
    let accounting = pool.accountant_for(exit_pubkey);
    pool.live_total.fetch_add(1, Ordering::AcqRel);
    let session = Arc::new(Session {
        id,
        ctx: ctx.clone(),
        exit_label: exit_log_label(&exit),
        bridge_addr: addr,
        connected_info: ConnectedInfo {
            protocol: "test".into(),
            exit,
            bridge: Some(addr),
        },
        connected_at,
        mux,
        accounting,
        open_streams: AtomicUsize::new(0),
        pending_opens: AtomicUsize::new(0),
        retired: AtomicBool::new(false),
        death_logged: AtomicBool::new(false),
    });
    (session, peer_mux)
}

fn insert_active(ctx: &AnyCtx<Config>, session: Arc<Session>) {
    let driver = geph5_rt::spawn(drive_active_session(ctx.clone(), session.clone()));
    ctx.get(POOL).insert(
        ActiveEntry {
            session,
            driver,
            dns_stall_until: None,
        },
        false,
    );
}

#[test]
fn bridge_and_exit_labels() {
    let mut exit = sample_exit();
    let direct_addr = SocketAddr::from((Ipv4Addr::new(198, 51, 100, 10), 443));
    let bridge_addr = SocketAddr::from((Ipv4Addr::new(203, 0, 113, 7), 9000));
    assert_eq!(bridge_addr_for_session(Some(direct_addr), &exit), None);
    assert_eq!(
        bridge_addr_for_session(Some(bridge_addr), &exit),
        Some(bridge_addr)
    );
    assert_eq!(bridge_addr_for_session(None, &exit), None);
    assert_eq!(exit_log_label(&exit), "Test/198.51.100.10");
    exit.city.clear();
    assert_eq!(exit_log_label(&exit), "198.51.100.10");
}

#[test]
fn inverse_square_weights_and_weighted_pick() {
    let fast = session_weight(80.0, 0.0);
    let close = session_weight(95.0, 0.0);
    let slow = session_weight(250.0, 0.0);
    assert!(fast / close < 1.5);
    assert!(fast / slow > 9.0);
    assert!((session_weight(20.0, 0.0) / session_weight(40.0, 0.0) - 4.0).abs() < 1e-9);
    assert!((session_weight(150.0, 0.0) / session_weight(300.0, 0.0) - 4.0).abs() < 1e-9);

    let weights = [1.0, 3.0, 6.0];
    assert_eq!(weighted_pick_index(&weights, 0.0), 0);
    assert_eq!(weighted_pick_index(&weights, 0.09), 0);
    assert_eq!(weighted_pick_index(&weights, 0.11), 1);
    assert_eq!(weighted_pick_index(&weights, 0.39), 1);
    assert_eq!(weighted_pick_index(&weights, 0.41), 2);
    assert_eq!(weighted_pick_index(&weights, 0.9999), 2);
}

#[test]
fn retired_session_is_excluded_and_drains_when_last_stream_drops() {
    geph5_rt::block_on(async {
        let ctx = test_ctx();
        let pool = ctx.get(POOL);
        let t0 = Instant::now();
        let (s1, p1) = dummy_session(&ctx, 1, [1; 32], t0);
        let (s2, _p2) = dummy_session(&ctx, 2, [1; 32], t0 + Duration::from_secs(1));
        let s1_weak = Arc::downgrade(&s1);

        insert_active(&ctx, s1.clone());
        insert_active(&ctx, s2.clone());

        let raw_stream = s1.mux.open(b"test").await.unwrap();
        let _peer_stream = p1.accept().await.unwrap();
        let wrapped = wrap_stream(&ctx, s1, raw_stream);

        assert_eq!(pool.retire_for_rotation(2), Some((1, 1)));
        for _ in 0..20 {
            assert_eq!(pool.select(None, false).unwrap().id, 2);
        }

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(s1_weak.upgrade().is_some());
        assert_eq!(pool.total_live(), 2);

        drop(wrapped);
        pool.notify
            .wait_until(|| (pool.total_live() == 1).then_some(()))
            .timeout(Duration::from_secs(1))
            .await
            .expect("retired session should drain and drop after last stream closes");
        assert!(s1_weak.upgrade().is_none());
        p1.wait_until_dead()
            .timeout(Duration::from_secs(1))
            .await
            .expect("peer mux should see EOF once drained session drops")
            .unwrap_err();

        pool.clear_active();
        drop(s2);
    });
}

#[test]
fn scale_down_prefers_idle_session_and_hands_off_bw_carrier() {
    geph5_rt::block_on(async {
        let ctx = test_ctx();
        ctx.get(IS_PLUS).store(true, Ordering::SeqCst);
        let pool = ctx.get(POOL);
        let t0 = Instant::now();
        let exit_pk = [9; 32];
        let (s1, p1) = dummy_session(&ctx, 1, exit_pk, t0);
        let (s2, p2) = dummy_session(&ctx, 2, exit_pk, t0 + Duration::from_secs(1));

        let raw_stream = s1.mux.open(b"busy").await.unwrap();
        let _peer_busy = p1.accept().await.unwrap();
        let _wrapped = wrap_stream(&ctx, s1.clone(), raw_stream);

        // Activate s2 first so s2 acquires the BW accounting carrier lock first.
        insert_active(&ctx, s2.clone());
        let bw_on_s2 = p2
            .accept()
            .timeout(Duration::from_secs(1))
            .await
            .expect("s2 should open !bw-accounting-2 carrier")
            .unwrap();
        assert_eq!(bw_on_s2.metadata(), b"!bw-accounting-2");

        insert_active(&ctx, s1.clone());

        assert_eq!(pool.retire_for_scale_down(Duration::ZERO), Some((2, 0)));
        assert_eq!(pool.active_count(), 1);

        let bw_on_s1 = p1
            .accept()
            .timeout(Duration::from_secs(1))
            .await
            .expect("s1 should take over !bw-accounting-2 after s2 retires")
            .unwrap();
        assert_eq!(bw_on_s1.metadata(), b"!bw-accounting-2");

        assert_eq!(pool.retire_for_scale_down(Duration::ZERO), None);
        pool.clear_active();
    });
}

#[test]
fn rotation_retires_outlier_or_fewest_streams() {
    geph5_rt::block_on(async {
        let ctx = test_ctx();
        let pool = ctx.get(POOL);
        let t0 = Instant::now();
        let (s1, _p1) = dummy_session(&ctx, 1, [2; 32], t0);
        let (s2, _p2) = dummy_session(&ctx, 2, [2; 32], t0 + Duration::from_secs(10));
        let (s3, _p3) = dummy_session(&ctx, 3, [2; 32], t0 + Duration::from_secs(20));
        let (s4, _p4) = dummy_session(&ctx, 4, [2; 32], t0 + Duration::from_secs(30));

        s1.mux.record_rtt(Duration::from_millis(50));
        s2.mux.record_rtt(Duration::from_millis(55));
        s3.mux.record_rtt(Duration::from_millis(250));
        s1.open_streams.store(2, Ordering::Relaxed);

        insert_active(&ctx, s1);
        insert_active(&ctx, s2);
        insert_active(&ctx, s3);
        insert_active(&ctx, s4);

        // First rotation evicts the slow outlier s3 (excluding newly added s4).
        assert_eq!(pool.retire_for_rotation(4), Some((3, 0)));
        // Next rotation has no outlier; s2 has 0 streams vs s1's 2 -> evicts s2.
        assert_eq!(pool.retire_for_rotation(4), Some((2, 0)));

        pool.clear_active();
    });
}

#[test]
fn open_tunnel_timeout_kills_session_and_triggers_cleanup() {
    geph5_rt::block_on(async {
        let ctx = test_ctx();
        let pool = ctx.get(POOL);
        let (s1, _peer1) = dummy_session(&ctx, 1, [3; 32], Instant::now());
        insert_active(&ctx, s1.clone());

        let cmd = RichTunnelCommand {
            protocol: "tcp".to_string(),
            host: "example.com:443".to_string(),
        };
        let res = open_tunnel_on_session_with_timeout(&ctx, &s1, &cmd, Duration::from_millis(50))
            .await;
        assert!(matches!(res, Err(OpenTunnelError::Transport(_))));
        assert!(!s1.mux.is_alive());
        assert!(pool.select(None, false).is_none());

        drop(s1);
        pool.notify
            .wait_until(|| (pool.total_live() == 0).then_some(()))
            .timeout(Duration::from_secs(1))
            .await
            .expect("driver should remove dead session promptly after kill");
    });
}

// Use real PicoMux streams and a length-prefixed reply. No DNS lookup or
// external socket is involved.
async fn reply_to_open(stream: &mut picomux::Stream, accept: bool) {
    use geph5_misc_rpc::tunnel_command::RichTunnelResponse;
    let response = if accept {
        RichTunnelResponse::Success {
            resolved_addr: "192.0.2.10:53".parse().unwrap(),
            open_ms: None,
        }
    } else {
        RichTunnelResponse::Fail("test denial".into())
    };
    geph5_misc_rpc::write_prepend_length(&serde_json::to_vec(&response).unwrap(), stream)
        .await
        .unwrap();
}

#[test]
fn dns_stall_is_bounded_and_uses_only_a_measured_same_exit() {
    geph5_rt::block_on(async {
        let ctx = test_ctx();
        let pool = ctx.get(POOL);
        let now = Instant::now();
        let (a, _pa) = dummy_session(&ctx, 1, [1; 32], now);
        let (b, _pb) = dummy_session(&ctx, 2, [1; 32], now);
        let (c, _pc) = dummy_session(&ctx, 3, [2; 32], now);
        insert_active(&ctx, a.clone());
        insert_active(&ctx, c.clone());
        c.mux.record_rtt(Duration::from_millis(20));
        // The peer may already have answered PicoMux's initial ping.
        // Insert the same-exit peer only after checking the wrong key.
        assert!(pool.dns_alternate(&a, now).is_none());
        b.mux.record_rtt(Duration::from_millis(180));
        insert_active(&ctx, b.clone());
        assert_eq!(pool.dns_alternate(&a, now).unwrap().id, b.id);
        assert!(pool.dns_alternate(&a, now).is_none());
        assert!(pool.dns_alternate(&b, now).is_none());
        for _ in 0..20 {
            assert_eq!(pool.select(Some(c.id), false).unwrap().id, b.id);
        }
        assert_eq!(pool.opens_since_scale_up(), 0);
        assert!(
            pool.dns_alternate(&a, now + Duration::from_secs(4))
                .is_some()
        );
        pool.remove_dead(b.id);
        assert_eq!(pool.select(Some(c.id), false).unwrap().id, a.id);
        pool.clear_active();
    });
}

#[test]
fn vpn_dns_slow_open_sends_payload_once_and_steers_new_streams() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    geph5_rt::block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            let ctx = test_ctx();
            let pool = ctx.get(POOL);
            let now = Instant::now();
            let (a, pa) = dummy_session(&ctx, 4, [9; 32], now);
            let (b, pb) = dummy_session(&ctx, 3, [9; 32], now);
            a.mux.record_rtt(Duration::from_millis(186));
            b.mux.record_rtt(Duration::from_millis(158));
            insert_active(&ctx, a.clone());
            let client = async {
                let mut pipe = if cfg!(windows) && crate::bound_dialer::binding_active() {
                    super::open_vpn_dns(&ctx, "192.0.2.10:53".parse().unwrap()).await
                } else {
                    super::tunnel::open_tunneled(
                        &ctx,
                        &RichTunnelCommand {
                            protocol: "udp".into(),
                            host: "192.0.2.10:53".into(),
                        },
                        true,
                    )
                    .await
                }
                .unwrap();
                assert_eq!(a.open_streams(), 0);
                assert_eq!(b.open_streams(), 1);
                assert_eq!(pool.opens_since_scale_up(), 1);
                assert_eq!(a.pending_opens.load(Ordering::Relaxed), 0);
                assert_eq!(b.pending_opens.load(Ordering::Relaxed), 0);
                pipe.write_all(b"\x03\0abc").await.unwrap();
                pipe.flush().await.unwrap();
                pipe
            };
            let server = async {
                let mut stuck = pa.accept().await.unwrap();
                insert_active(&ctx, b.clone());
                let mut spare = pb.accept().await.unwrap();
                assert_eq!(pool.select(None, false).unwrap().id, b.id);
                reply_to_open(&mut spare, true).await;
                let mut payload = [0u8; 5];
                spare.read_exact(&mut payload).await.unwrap();
                assert_eq!(&payload, b"\x03\0abc");
                assert!(!matches!(stuck.read(&mut payload).await, Ok(n) if n > 0));
                assert!(a.mux.is_alive() && b.mux.is_alive());
            };
            let (pipe, ()) = tokio::join!(client, server);

            drop(pipe);
            assert_eq!(b.open_streams(), 0);
            pool.clear_active();
        })
        .await
        .unwrap();
    });
}

#[test]
fn vpn_dns_cancelled_open_cleans_up_both_attempts() {
    geph5_rt::block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            let ctx = test_ctx();
            let pool = ctx.get(POOL);
            let (a, pa) = dummy_session(&ctx, 1, [1; 32], Instant::now());
            let (b, pb) = dummy_session(&ctx, 2, [1; 32], Instant::now());
            a.mux.record_rtt(Duration::from_millis(180));
            b.mux.record_rtt(Duration::from_millis(160));
            insert_active(&ctx, a.clone());
            let cmd = RichTunnelCommand {
                protocol: "udp".into(),
                host: "192.0.2.10:53".into(),
            };
            let request = Box::pin(super::tunnel::open_tunneled(&ctx, &cmd, true));
            let server = async {
                let _first = pa.accept().await.unwrap();
                insert_active(&ctx, b.clone());
                let _second = pb.accept().await.unwrap();
                assert_eq!(a.pending_opens.load(Ordering::Relaxed), 1);
                assert_eq!(b.pending_opens.load(Ordering::Relaxed), 1);
            };
            tokio::select! {
                _ = request => panic!("neither OPEN was acknowledged"),
                () = server => {}
            }
            for s in [a, b] {
                assert_eq!(s.pending_opens.load(Ordering::Relaxed), 0);
                assert_eq!(s.open_streams(), 0);
                assert!(s.mux.is_alive());
            }
            pool.clear_active();
        })
        .await
        .unwrap();
    });
}

#[test]
fn slow_tcp_open_never_starts_a_second_connection() {
    geph5_rt::block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            let ctx = test_ctx();
            let (a, pa) = dummy_session(&ctx, 1, [3; 32], Instant::now());
            let (b, pb) = dummy_session(&ctx, 2, [3; 32], Instant::now());
            a.mux.record_rtt(Duration::from_millis(160));
            b.mux.record_rtt(Duration::from_millis(160));
            insert_active(&ctx, a);
            let server = async {
                let mut first = pa.accept().await.unwrap();
                insert_active(&ctx, b);
                assert!(
                    tokio::time::timeout(Duration::from_millis(700), pb.accept())
                        .await
                        .is_err()
                );
                reply_to_open(&mut first, true).await;
                first
            };
            let (outcome, _first) =
                tokio::join!(super::open_conn(&ctx, "tcp", "192.0.2.10:443"), server);
            assert!(outcome.is_ok());
            ctx.get(POOL).clear_active();
        })
        .await
        .unwrap();
    });
}

#[test]
fn vpn_dns_failed_alternate_keeps_original_and_rejection_is_terminal() {
    geph5_rt::block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            for primary_rejected in [false, true] {
                let ctx = test_ctx();
                let pool = ctx.get(POOL);
                let (a, pa) = dummy_session(&ctx, 1, [8; 32], Instant::now());
                let (b, pb) = dummy_session(&ctx, 2, [8; 32], Instant::now());
                insert_active(&ctx, a.clone());
                a.mux.record_rtt(Duration::from_millis(160));
                b.mux.record_rtt(Duration::from_millis(165));
                let cmd = RichTunnelCommand {
                    protocol: "udp".into(),
                    host: "192.0.2.10:53".into(),
                };
                let server = async {
                    let mut first = pa.accept().await.unwrap();
                    insert_active(&ctx, b.clone());
                    if !primary_rejected {
                        let mut spare = pb.accept().await.unwrap();
                        reply_to_open(&mut spare, false).await;
                        while b.pending_opens.load(Ordering::Relaxed) > 0 {
                            tokio::task::yield_now().await;
                        }
                    }
                    reply_to_open(&mut first, !primary_rejected).await;
                    first
                };
                let (outcome, _first) =
                    tokio::join!(super::tunnel::open_tunneled(&ctx, &cmd, true), server);
                if primary_rejected {
                    assert!(outcome.err().unwrap().to_string().contains("test denial"));
                    assert!(
                        tokio::time::timeout(Duration::from_millis(30), pb.accept())
                            .await
                            .is_err()
                    );
                } else {
                    assert!(outcome.is_ok());
                    assert_eq!(a.open_streams(), 1);
                }
                assert_eq!(b.open_streams(), 0);
                assert_eq!(pool.opens_since_scale_up(), 1);
                pool.clear_active();
            }
        })
        .await
        .unwrap();
    });
}

// Real PicoMux sends a ping as soon as it starts. Let the first sample
// settle before injecting a deterministic history into scheduling tests.
async fn measured(s: &Session, millis: u64) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while s.mux.ping_stats().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for _ in 0..32 {
        s.mux.record_rtt(Duration::from_millis(millis));
    }
}

#[test]
fn vpn_bridge_balance_and_group_loss_recovery() {
    geph5_rt::block_on(async {
        let ctx = test_ctx();
        let pool = ctx.get(POOL);
        let now = Instant::now();
        let (a, _pa) = dummy_session(&ctx, 1, [5; 32], now);
        let (mut b, _pb) = dummy_session(&ctx, 2, [5; 32], now);
        let (c, _pc) = dummy_session(&ctx, 3, [5; 32], now);
        let second = Arc::get_mut(&mut b).unwrap();
        second.bridge_addr = SocketAddr::new(a.bridge_addr.ip(), 8443);
        second.connected_info.bridge = Some(second.bridge_addr);
        measured(&a, 160).await;
        measured(&b, 165).await;
        measured(&c, 180).await;
        let best =
            || super::pool::best_measured_bridge([a.as_ref(), b.as_ref(), c.as_ref()].into_iter());
        assert_eq!(best(), Some(c.bridge_addr));
        measured(&c, 370).await;
        assert_eq!(best(), Some(a.bridge_addr));
        insert_active(&ctx, a.clone());
        insert_active(&ctx, b.clone());
        insert_active(&ctx, c.clone());
        assert!(!pool.reserve_diversification(a.bridge_addr, now));
        pool.remove_dead(c.id);
        if cfg!(windows) && crate::bound_dialer::binding_active() {
            assert!(!pool.reserve_diversification(a.bridge_addr, now + Duration::from_secs(10)));
        }
        let later = now + Duration::from_secs(40);
        assert!(pool.reserve_diversification(a.bridge_addr, later));
        assert!(!pool.reserve_diversification(b.bridge_addr, later + Duration::from_secs(5)));
        assert!(pool.reserve_diversification(b.bridge_addr, later + Duration::from_secs(60)));
        pool.clear_active();
    });
}

#[test]
fn vpn_rotation_preserves_last_distinct_ip() {
    geph5_rt::block_on(async {
        let ctx = test_ctx();
        let pool = ctx.get(POOL);
        let now = Instant::now();
        let (a, _pa) = dummy_session(&ctx, 1, [7; 32], now);
        let (b, _pb) = dummy_session(&ctx, 2, [7; 32], now);
        let (mut replacement, _pc) = dummy_session(&ctx, 3, [7; 32], now);
        let fresh = Arc::get_mut(&mut replacement).unwrap();
        fresh.bridge_addr = a.bridge_addr;
        fresh.connected_info.bridge = Some(a.bridge_addr);
        measured(&a, 180).await;
        measured(&b, 180).await;
        a.open_streams.store(2, Ordering::Relaxed);
        insert_active(&ctx, a);
        insert_active(&ctx, b);
        insert_active(&ctx, replacement);
        let expected = if cfg!(windows) && crate::bound_dialer::binding_active() {
            (1, 2)
        } else {
            (2, 0)
        };
        assert_eq!(pool.retire_for_rotation(3), Some(expected));
        pool.clear_active();
    });
}
