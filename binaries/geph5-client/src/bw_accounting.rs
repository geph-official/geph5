use base64::{Engine, prelude::BASE64_STANDARD_NO_PAD};
use futures_concurrency::future::Race;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use stdcode::StdcodeSerializeExt;

use crate::{Config, auth::IS_PLUS, bw_token::bw_token_consume};
use anyctx::AnyCtx;
use std::sync::atomic::{AtomicU64, Ordering};

const BW_TOKEN_BYTES: u64 = 10_000_000;

/// Shared client-side bandwidth accounting state for all sessions connected to
/// the same exit (whose `BwAccount` is shared per `(level, token)`).
pub struct BwAccountant {
    force_refresh_tx: async_channel::Sender<()>,
    force_refresh_rx: async_channel::Receiver<()>,
    accounted_bytes: AtomicU64,
    /// Ensures at most one active session per exit carries the `!bw-accounting-2` stream.
    carrier_lock: tokio::sync::Mutex<()>,
}

impl Default for BwAccountant {
    fn default() -> Self {
        Self::new()
    }
}

impl BwAccountant {
    pub fn new() -> Self {
        let (force_refresh_tx, force_refresh_rx) = async_channel::unbounded();
        Self {
            force_refresh_tx,
            force_refresh_rx,
            accounted_bytes: AtomicU64::new(0),
            carrier_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Acquires exclusive ownership of the `!bw-accounting-2` carrier role for this exit.
    pub async fn acquire_carrier(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.carrier_lock.lock().await
    }

    pub fn notify_bytes(&self, ctx: &AnyCtx<Config>, consumed: usize) {
        if !ctx.get(IS_PLUS).load(Ordering::SeqCst) {
            return;
        }

        let old_bytes = self
            .accounted_bytes
            .fetch_add(consumed as u64, Ordering::SeqCst);
        let new_bytes = old_bytes + consumed as u64;
        let tokens_due = new_bytes / BW_TOKEN_BYTES - old_bytes / BW_TOKEN_BYTES;

        for _ in 0..tokens_due {
            let _ = self.force_refresh_tx.try_send(());
        }
    }
}

/// Handles the exit-to-client bandwidth accounting protocol on one carrier stream.
#[tracing::instrument(skip_all)]
pub async fn bw_accounting_client_loop(
    ctx: AnyCtx<Config>,
    stream: picomux::Stream,
    accounting: std::sync::Arc<BwAccountant>,
) -> anyhow::Result<()> {
    tracing::debug!("starting bandwidth accounting");

    let (mut read, mut write) = tokio::io::split(stream);

    let read_fut = {
        let accounting = accounting.clone();
        async move {
            let mut buf = [0u8; 8];

            loop {
                read.read_exact(&mut buf).await?;
                let current_bytes = u64::from_be_bytes(buf);

                if current_bytes == 0 {
                    tracing::debug!("remote bandwidth allowance reached zero, forcing token send");
                    let _ = accounting.force_refresh_tx.send(()).await;
                }
            }
        }
    };

    let write_fut = async {
        while accounting.force_refresh_rx.recv().await.is_ok() {
            if !ctx.get(IS_PLUS).load(Ordering::SeqCst) {
                tracing::debug!("not plus, skipping bandwidth token send");
                continue;
            }

            let (token, sig) = bw_token_consume(&ctx).await?;

            let enc = BASE64_STANDARD_NO_PAD.encode((token, sig).stdcode());
            write.write_all(enc.as_bytes()).await?;
            write.write_all(b"\n").await?;
            tracing::debug!("consuming a bandwidth token");
        }
        Ok(())
    };

    (read_fut, write_fut).race().await
}
