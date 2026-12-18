//! Postgres job queue: one worker task claims queued jobs with `FOR UPDATE SKIP LOCKED`.
use sqlx::PgPool;
use std::time::Duration;

const MAX_ATTEMPTS: i32 = 3;

/// Queues `kind` unless one is already queued or running.
pub async fn enqueue_once(db: &PgPool, kind: &str, payload: serde_json::Value) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO jobs (kind, payload) SELECT $1, $2
         WHERE NOT EXISTS (SELECT 1 FROM jobs WHERE kind = $1 AND status IN ('queued', 'running'))",
    )
    .bind(kind)
    .bind(payload)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn is_active(db: &PgPool, kind: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM jobs WHERE kind = $1 AND status IN ('queued', 'running'))")
        .bind(kind)
        .fetch_one(db)
        .await
}

/// Requeues jobs a previous process left running, then starts the worker loop.
pub async fn start(db: PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE jobs SET status = 'queued' WHERE status = 'running'").execute(&db).await?;
    tokio::spawn(async move {
        loop {
            match claim(&db).await {
                Ok(Some(job)) => finish(&db, job).await,
                // shortcut: polls every 2s; switch to LISTEN/NOTIFY if job latency starts to matter.
                Ok(None) => tokio::time::sleep(Duration::from_secs(2)).await,
                Err(e) => {
                    tracing::error!("claiming job: {e}");
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            }
        }
    });
    Ok(())
}

struct Job {
    id: i64,
    kind: String,
    payload: serde_json::Value,
    attempts: i32,
}

async fn claim(db: &PgPool) -> Result<Option<Job>, sqlx::Error> {
    let row: Option<(i64, String, serde_json::Value, i32)> = sqlx::query_as(
        "UPDATE jobs SET status = 'running', attempts = attempts + 1
         WHERE id = (SELECT id FROM jobs WHERE status = 'queued' AND run_at <= now()
                     ORDER BY run_at, id FOR UPDATE SKIP LOCKED LIMIT 1)
         RETURNING id, kind, payload, attempts",
    )
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(id, kind, payload, attempts)| Job { id, kind, payload, attempts }))
}

async fn finish(db: &PgPool, job: Job) {
    let result = run(db, &job.kind, &job.payload).await;
    let q = match &result {
        Ok(()) => sqlx::query("UPDATE jobs SET status = 'done', error = NULL, finished_at = now() WHERE id = $1").bind(job.id),
        Err(e) => {
            tracing::warn!("job {} ({}) attempt {} failed: {e:#}", job.id, job.kind, job.attempts);
            let retry = job.attempts < MAX_ATTEMPTS;
            sqlx::query(
                "UPDATE jobs SET status = CASE WHEN $2 THEN 'queued' ELSE 'failed' END, error = $3,
                 run_at = now() + make_interval(mins => attempts), finished_at = CASE WHEN $2 THEN NULL ELSE now() END
                 WHERE id = $1",
            )
            .bind(job.id)
            .bind(retry)
            .bind(format!("{e:#}"))
        }
    };
    if let Err(e) = q.execute(db).await {
        tracing::error!("saving job {} result: {e}", job.id);
    }
}

async fn run(db: &PgPool, kind: &str, _payload: &serde_json::Value) -> anyhow::Result<()> {
    match kind {
        "library_scan" => crate::library::run_scan(db).await,
        _ => anyhow::bail!("unknown job kind {kind}"),
    }
}
