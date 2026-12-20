use anyctx::AnyCtx;
use event_listener::Event;
use sqlx::{Row, pool::PoolOptions};
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use std::{str::FromStr, time::Duration};
use stdcode::StdcodeSerializeExt;

use crate::client::{Config, CtxField};

fn resolve_db_path(ctx: &AnyCtx<Config>) -> String {
    ctx.init()
        .cache
        .as_ref()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| {
            dirs::config_dir()
                .map(|config_dir| {
                    config_dir
                        .join(format!(
                            "geph5-persist-{}.db",
                            hex::encode(blake3::hash(&ctx.init().credentials.stdcode()).as_bytes())
                        ))
                        .to_string_lossy()
                        .to_string()
                })
                .unwrap_or_else(|| {
                    tracing::error!(
                        "No cache path configured and dirs::config_dir() unavailable; falling back \
                         to in-memory database. Set the `cache` field in geph5-client's config to \
                         avoid hitting broker rate limits."
                    );
                    ":memory:".into()
                })
        })
}

fn connect_uri_for(db_path: &str) -> String {
    if db_path == ":memory:" || db_path == "sqlite::memory:" {
        format!(
            "file:geph5-mem-{:016x}?mode=memory&cache=shared",
            rand::random::<u64>()
        )
    } else {
        db_path.to_string()
    }
}

pub static DATABASE: CtxField<SqlitePool> = |ctx| {
    let db_path = resolve_db_path(ctx);
    tracing::debug!("INITIALIZING DATABASE");
    // Give each `:memory:` context its own named shared-cache URI so multiple
    // pooled connections share the same in-memory DB without colliding with
    // other `Client` instances in the same process (e.g. parallel tests).
    let connect_uri = connect_uri_for(&db_path);
    let options = SqliteConnectOptions::from_str(&connect_uri)
        .unwrap()
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(30));

    // `connect_lazy_with` builds the pool synchronously (no `block_on`, so this
    // works from inside the tokio runtime); the schema is created on first use
    // via `after_connect`. Multiple connections in WAL mode let readers
    // (auth/route lookups) proceed without stalling behind background writes;
    // multi-statement write transactions use `BEGIN IMMEDIATE` + `busy_timeout`
    // so concurrent writers queue cleanly instead of hitting `SQLITE_BUSY_SNAPSHOT`.
    PoolOptions::new()
        .min_connections(1)
        .max_connections(8)
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS misc (
                        key TEXT PRIMARY KEY,
                        value BLOB NOT NULL
                    );",
                )
                .execute(&mut *conn)
                .await?;
                Ok(())
            })
        })
        .connect_lazy_with(options)
};

static EVENT: CtxField<Event> = |_| Event::new();

pub async fn db_write(ctx: &AnyCtx<Config>, key: &str, value: &[u8]) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO misc (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
        .bind(key)
        .bind(value)
        .execute(ctx.get(DATABASE))
        .await?;
    ctx.get(EVENT).notify(usize::MAX);
    Ok(())
}

pub async fn db_read(ctx: &AnyCtx<Config>, key: &str) -> Result<Option<Vec<u8>>, sqlx::Error> {
    let result = sqlx::query("SELECT value FROM misc WHERE key = ?")
        .bind(key)
        .fetch_optional(ctx.get(DATABASE))
        .await?
        .map(|row| row.get("value"));
    Ok(result)
}

pub(crate) async fn db_write_batch(
    ctx: &AnyCtx<Config>,
    entries: &[(String, Vec<u8>)],
) -> Result<(), sqlx::Error> {
    let mut txn = ctx.get(DATABASE).begin_with("BEGIN IMMEDIATE").await?;
    for (key, value) in entries {
        sqlx::query("INSERT INTO misc (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(key)
            .bind(value)
            .execute(&mut *txn)
            .await?;
    }
    txn.commit().await?;
    ctx.get(EVENT).notify(usize::MAX);
    Ok(())
}

pub async fn db_read_or_wait(ctx: &AnyCtx<Config>, key: &str) -> Result<Vec<u8>, sqlx::Error> {
    loop {
        let event = ctx.get(EVENT).listen();
        let result = db_read(ctx, key).await?;
        match result {
            Some(val) => return Ok(val),
            None => event.await,
        }
    }
}

pub async fn db_remove(ctx: &AnyCtx<Config>, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM misc WHERE key = ?")
        .bind(key)
        .execute(ctx.get(DATABASE))
        .await?;
    ctx.get(EVENT).notify(usize::MAX);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn file_backed_reads_do_not_block_behind_open_writer() {
        let path = std::env::temp_dir().join(format!(
            "geph5-db-concurrent-read-{}.db",
            rand::random::<u64>()
        ));
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "exit_constraint": "auto",
            "dry_run": true,
            "cache": path,
        }))
        .unwrap();
        let ctx = AnyCtx::new(cfg);

        db_write(&ctx, "auth_token", b"tok").await.unwrap();

        // Hold an open write transaction on one pooled connection (simulating a
        // slow startup DELETE FROM logs). WAL readers must still finish immediately.
        let mut txn = ctx.get(DATABASE).begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query("INSERT INTO misc (key, value) VALUES (?, ?)")
            .bind("in_flight")
            .bind(b"val".as_slice())
            .execute(&mut *txn)
            .await
            .unwrap();

        let val = tokio::time::timeout(Duration::from_secs(1), db_read(&ctx, "auth_token"))
            .await
            .expect("read must not stall behind an active writer")
            .unwrap();
        assert_eq!(val.as_deref(), Some(b"tok".as_slice()));

        txn.commit().await.unwrap();
        ctx.get(DATABASE).close().await;
        for sfx in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{sfx}", path.display()));
        }
    }

    #[tokio::test]
    async fn memory_dbs_share_across_pool_connections_but_stay_isolated_per_context() {
        let make_ctx = || {
            let cfg: Config = serde_json::from_value(serde_json::json!({
                "exit_constraint": "auto",
                "dry_run": true,
                "cache": ":memory:",
            }))
            .unwrap();
            AnyCtx::new(cfg)
        };

        let ctx_a = make_ctx();
        let ctx_b = make_ctx();
        db_write(&ctx_a, "k", b"from_a").await.unwrap();
        assert_eq!(db_read(&ctx_b, "k").await.unwrap(), None);

        // Acquiring a second connection from ctx_a's pool sees the same in-memory data.
        let _c1 = ctx_a.get(DATABASE).acquire().await.unwrap();
        let val = db_read(&ctx_a, "k").await.unwrap();
        assert_eq!(val.as_deref(), Some(b"from_a".as_slice()));
    }
}
