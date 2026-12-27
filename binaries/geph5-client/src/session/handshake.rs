use anyctx::AnyCtx;
use anyhow::Context;
use bytes::Bytes;
use ed25519_dalek::VerifyingKey;
use geph5_broker_protocol::AccountLevel;
use geph5_misc_rpc::{
    client_control::ConnectedInfo,
    exit::{ClientCryptHello, ClientExitCryptPipe, ClientHello, ExitHello, ExitHelloInner},
    read_prepend_length, write_prepend_length,
};
use geph5_rt::TimeoutExt;
use picomux::{LivenessConfig, PicoMux};
use rand::Rng;
use sillad::{EitherPipe, Pipe, dialer::Dialer as _};
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use stdcode::StdcodeSerializeExt;

use crate::{
    Config, auth::get_connect_token, early_death::EARLY_DEATHS, get_dialer::get_dialer_preferring,
};

use super::pool::{NEXT_SESSION_ID, POOL, Session};

pub(super) struct HandshakenSession {
    pub(super) session: Arc<Session>,
    pub(super) dial_ms: u128,
    pub(super) auth_ms: u128,
    pub(super) level: Option<AccountLevel>,
}

pub(super) fn dial_backoff(failures: f64) -> Duration {
    Duration::from_secs_f64((rand::rng().random_range(0.0..0.1) * failures.exp2()).min(120.0))
}

pub(super) fn dial_timeout(failures: f64) -> Duration {
    Duration::from_secs_f64((rand::rng().random_range(30.0..60.0) * failures.exp2()).min(120.0))
}

pub(super) fn bridge_addr_for_session(
    remote_addr: Option<SocketAddr>,
    exit: &geph5_broker_protocol::ExitDescriptor,
) -> Option<SocketAddr> {
    remote_addr.filter(|remote_addr| remote_addr.ip() != exit.c2e_listen.ip())
}

pub(super) fn exit_log_label(exit: &geph5_broker_protocol::ExitDescriptor) -> String {
    let exit_ip = exit.b2e_listen.ip();
    if exit.city.is_empty() {
        exit_ip.to_string()
    } else {
        format!("{}/{exit_ip}", exit.city)
    }
}

/// Dials a route, performs the exit authentication handshake, starts `PicoMux`,
/// registers session metadata, and returns a ready-to-activate `Session`.
pub(super) async fn establish_session(
    ctx: &AnyCtx<Config>,
    preferred_addr: Option<SocketAddr>,
    timeout_time: Duration,
) -> anyhow::Result<HandshakenSession> {
    let (mux, protocol, pubkey, exit, addr, connected_at, dial_ms, auth_ms, level) = async {
        // Ensure we have valid connect credentials before fetching/dialing a
        // route so we don't spam connections while auth is minting a token.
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
        let protocol = authed_pipe.protocol().to_string();
        let mux = start_mux(authed_pipe);
        let cfg = ctx.init();
        let require_pong = cfg!(windows)
            && crate::bound_dialer::binding_active()
            && !cfg.allow_direct
            && cfg.diagnostic_route.is_none()
            && !matches!(
                cfg.exit_constraint,
                geph5_broker_protocol::ExitConstraint::Direct(_)
            );
        register_mux(&mux, &serde_json::to_vec(&cfg.sess_metadata)?, require_pong)
            .await
            .inspect_err(|_| ctx.get(EARLY_DEATHS).record(addr, connected_at.elapsed()))?;

        anyhow::Ok((
            mux,
            protocol,
            pubkey,
            exit,
            addr,
            connected_at,
            dial_ms,
            auth_ms,
            level,
        ))
    }
    .timeout(timeout_time)
    .await
    .context("overall dial/mux/auth timeout")??;

    let connected_info = ConnectedInfo {
        protocol,
        exit: exit.clone(),
        bridge: bridge_addr_for_session(Some(addr), &exit),
    };

    let pool = ctx.get(POOL);
    let accounting = pool.accountant_for(pubkey.to_bytes());
    pool.live_total.fetch_add(1, Ordering::AcqRel);
    let session = Arc::new(Session {
        id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
        ctx: ctx.clone(),
        exit_label: exit_log_label(&exit),
        bridge_addr: addr,
        connected_info,
        connected_at,
        mux,
        accounting,
        open_streams: AtomicUsize::new(0),
        pending_opens: AtomicUsize::new(0),
        retired: AtomicBool::new(false),
        death_logged: AtomicBool::new(false),
    });

    Ok(HandshakenSession {
        session,
        dial_ms,
        auth_ms,
        level,
    })
}

async fn register_mux(mux: &PicoMux, metadata: &[u8], require_pong: bool) -> std::io::Result<()> {
    // OPEN completes locally. Wait for the existing liveness exchange before
    // publishing a bound VPN bridge or replacing an active session with it.
    mux.open(metadata).await?;
    if require_pong {
        mux.wait_for_first_pong().await?;
    }
    Ok(())
}

fn start_mux(authed_pipe: impl Pipe) -> PicoMux {
    let (read, write) = tokio::io::split(authed_pipe);
    let mut mux = PicoMux::new(read, write);
    mux.set_liveness(LivenessConfig {
        ping_interval: Duration::from_secs(rand::rng().random_range(120..=180)),
        timeout: Duration::from_secs(30),
    });
    mux.set_debloat(true);
    mux
}

async fn session_credentials(ctx: &AnyCtx<Config>) -> anyhow::Result<(Option<AccountLevel>, Bytes)> {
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
                ExitHelloInner::SharedSecretResponse(response_mac) if mac == response_mac => {
                    tracing::trace!(server, "authentication successful with shared secret");
                    Ok(EitherPipe::Left(pipe))
                }
                ExitHelloInner::SharedSecretResponse(_) => {
                    anyhow::bail!("authentication failed with shared secret")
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
            let exit_hello: ExitHello =
                stdcode::deserialize(&read_prepend_length(&mut pipe).await?)
                    .context("could not deserialize exit hello")?;
            let signed_value = (&client_hello, &exit_hello.inner).stdcode();
            pubkey
                .verify_strict(&signed_value, &exit_hello.signature)
                .context("exit hello failed validation")?;
            match exit_hello.inner {
                ExitHelloInner::Reject(reason) => {
                    anyhow::bail!("exit rejected our authentication attempt: {reason}")
                }
                ExitHelloInner::SharedSecretResponse(_) => {
                    anyhow::bail!("exit sent a shared-secret response to full authentication")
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
    use tokio::time::timeout;

    #[tokio::test]
    async fn vpn_registration_waits_for_the_peer_after_local_open() {
        let (client, server) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client);
        let mux = PicoMux::new(read, write);
        let mut ready = std::pin::pin!(register_mux(&mux, b"{}", true));

        // The peer has not read anything, but a local SYN fits in the buffer.
        assert!(
            timeout(Duration::from_millis(100), &mut ready)
                .await
                .is_err(),
            "local metadata enqueue must not activate a VPN bridge"
        );
        let (read, write) = tokio::io::split(server);
        let peer = PicoMux::new(read, write);
        timeout(Duration::from_secs(2), ready)
            .await
            .unwrap()
            .unwrap();
        let stream = timeout(Duration::from_secs(2), peer.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stream.metadata(), b"{}");
    }

    #[tokio::test]
    async fn ordinary_registration_still_only_queues_metadata() {
        let (client, _silent_peer) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client);
        let mux = PicoMux::new(read, write);
        timeout(Duration::from_secs(2), register_mux(&mux, b"{}", false))
            .await
            .unwrap()
            .unwrap();
    }
}
