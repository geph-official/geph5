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
    ctx.get(POOL).insert(ActiveEntry { session, driver }, false);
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

#[tokio::test]
async fn open_conn_returns_the_exit_resolved_address_for_socks_udp() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let ctx = test_ctx();
    let (session, peer_mux) = dummy_session(&ctx, 1, [3; 32], Instant::now());
    insert_active(&ctx, session);
    let resolved: SocketAddr = "1.1.1.1:123".parse().unwrap();
    let server = tokio::spawn(async move {
        let mut stream = peer_mux.accept().await.unwrap();
        let cmd: RichTunnelCommand = serde_json::from_slice(stream.metadata()).unwrap();
        assert_eq!(cmd.protocol, "udp");
        assert_eq!(cmd.host, "example.com:123");
        geph5_misc_rpc::write_prepend_length(
            &serde_json::to_vec(&geph5_misc_rpc::tunnel_command::RichTunnelResponse::Success {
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

    let (mut stream, actual) = super::tunnel::open_conn_with_addr(&ctx, "udp", "example.com:123")
        .await
        .unwrap();
    assert_eq!(actual, resolved);
    stream.write_all(b"ping").await.unwrap();
    let mut bytes = [0; 4];
    stream.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"pong");
    drop(stream);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap();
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
