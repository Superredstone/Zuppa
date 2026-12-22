//! Logs page: tracing events saved to the `logs` table.
use askama::Template;
use axum::{
    Form, Router,
    extract::{Query, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use sqlx::PgPool;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::{Event, Level, Subscriber, field::Field};

use crate::{
    AppError, AppState,
    auth::User,
    library::{set_setting, setting_num},
    render,
};

pub const DAYS: &str = "logs.days";
const PAGE: i64 = 100;

pub struct Entry {
    at: DateTime<Utc>,
    level: String,
    target: String,
    message: String,
}

/// Which events get saved: our own at info and above, warnings and errors from anything but sqlx
/// (saving a log line runs a query; logging that query would loop).
fn keep(target: &str, level: &Level) -> bool {
    if target.starts_with("sqlx") {
        return false;
    }
    *level <= Level::WARN || (target.starts_with("zuppa") && *level <= Level::INFO)
}

pub struct Layer(UnboundedSender<Entry>);

/// The tracing layer plus the receiver to hand to `start` once the database is up.
pub fn layer() -> (Layer, UnboundedReceiver<Entry>) {
    let (tx, rx) = unbounded_channel();
    (Layer(tx), rx)
}

#[derive(Default)]
struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, "{}={value:?}", field.name());
        }
    }
}

impl<S: Subscriber> tracing_subscriber::Layer<S> for Layer {
    fn on_event(&self, event: &Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let meta = event.metadata();
        if !keep(meta.target(), meta.level()) {
            return;
        }
        let mut m = Message::default();
        event.record(&mut m);
        let _ = self.0.send(Entry { at: Utc::now(), level: meta.level().to_string(), target: meta.target().into(), message: m.0 });
    }
}

/// Writes queued entries in batches and deletes old ones daily.
pub fn start(db: PgPool, mut rx: UnboundedReceiver<Entry>) {
    let db2 = db.clone();
    tokio::spawn(async move {
        while let Some(first) = rx.recv().await {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let mut batch = vec![first];
            while batch.len() < 500 {
                match rx.try_recv() {
                    Ok(e) => batch.push(e),
                    Err(_) => break,
                }
            }
            let (mut at, mut level, mut target, mut message) = (vec![], vec![], vec![], vec![]);
            for e in batch {
                at.push(e.at);
                level.push(e.level);
                target.push(e.target);
                message.push(e.message);
            }
            let r = sqlx::query(
                "INSERT INTO logs (at, level, target, message)
                 SELECT * FROM UNNEST($1::timestamptz[], $2::text[], $3::text[], $4::text[])",
            )
            .bind(at)
            .bind(level)
            .bind(target)
            .bind(message)
            .execute(&db)
            .await;
            if let Err(e) = r {
                eprintln!("saving logs failed: {e}"); // not tracing: that would queue another entry
            }
        }
    });
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
        loop {
            tick.tick().await;
            if let Err(e) = prune(&db2).await {
                tracing::warn!("pruning logs failed: {e}");
            }
        }
    });
}

async fn prune(db: &PgPool) -> Result<(), sqlx::Error> {
    let days: i32 = setting_num(db, DAYS, 14).await?;
    sqlx::query("DELETE FROM logs WHERE at < now() - make_interval(days => $1)").bind(days).execute(db).await?;
    Ok(())
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/logs", get(page))
        .route("/logs/list", get(list))
        .route("/logs/days", post(save_days))
        .route("/logs/clear", post(clear))
}

#[derive(Deserialize, Default)]
struct Filter {
    /// "error", "warn" or empty for everything saved.
    #[serde(default)]
    level: String,
    #[serde(default)]
    q: String,
    before: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    at: DateTime<Utc>,
    level: String,
    target: String,
    message: String,
}

impl Row {
    fn time(&self) -> String {
        self.at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string()
    }
    fn color(&self) -> &'static str {
        match self.level.as_str() {
            "ERROR" => "is-danger",
            "WARN" => "is-warning",
            _ => "is-info",
        }
    }
}

fn levels(level: &str) -> Vec<&'static str> {
    match level {
        "error" => vec!["ERROR"],
        "warn" => vec!["ERROR", "WARN"],
        _ => vec!["ERROR", "WARN", "INFO"],
    }
}

async fn rows(db: &PgPool, f: &Filter) -> Result<Vec<Row>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, at, level, target, message FROM logs
         WHERE level = ANY($1) AND ($2 = '' OR message ILIKE '%' || $2 || '%')
           AND ($3::BIGINT IS NULL OR id < $3)
         ORDER BY id DESC LIMIT $4",
    )
    .bind(levels(&f.level))
    .bind(f.q.trim())
    .bind(f.before)
    .bind(PAGE)
    .fetch_all(db)
    .await
}

/// A page of log entries for MCP, newest first.
pub(crate) async fn entries(db: &PgPool, level: String, q: String, before: Option<i64>) -> Result<serde_json::Value, sqlx::Error> {
    Ok(rows(db, &Filter { level, q, before })
        .await?
        .iter()
        .map(|r| serde_json::json!({ "id": r.id, "time": r.time(), "level": r.level, "source": r.target, "message": r.message }))
        .collect())
}

#[derive(Template)]
#[template(path = "logs.html")]
struct LogsPage {
    user: Option<User>,
    days: i32,
}

#[derive(Template)]
#[template(path = "logs_list.html")]
struct LogsList {
    rows: Vec<Row>,
    /// Id to load older rows before, if there may be any.
    more: Option<i64>,
    /// Full table, or only rows appended by "Load more".
    first: bool,
}

async fn page(user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    render(LogsPage { user: Some(user), days: setting_num(&s.db, DAYS, 14).await? })
}

async fn list(_: User, State(s): State<AppState>, Query(f): Query<Filter>) -> Result<Response, AppError> {
    let rows = rows(&s.db, &f).await?;
    let more = rows.last().filter(|_| rows.len() as i64 == PAGE).map(|r| r.id);
    render(LogsList { first: f.before.is_none(), rows, more })
}

#[derive(Deserialize)]
struct Days {
    days: u32,
}

async fn save_days(_: User, State(s): State<AppState>, Form(d): Form<Days>) -> Result<Response, AppError> {
    set_setting(&s.db, DAYS, &d.days.max(1).to_string()).await?;
    prune(&s.db).await?;
    Ok(Redirect::to("/logs").into_response())
}

async fn clear(_: User, State(s): State<AppState>) -> Result<Response, AppError> {
    sqlx::query("DELETE FROM logs").execute(&s.db).await?;
    Ok(Redirect::to("/logs").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_own_info_and_any_warning() {
        assert!(keep("zuppa::downloads", &Level::INFO));
        assert!(!keep("zuppa::downloads", &Level::DEBUG));
        assert!(!keep("tower_http::trace", &Level::INFO));
        assert!(keep("reqwest", &Level::WARN));
        assert!(keep("hyper", &Level::ERROR));
        assert!(!keep("sqlx::query", &Level::WARN));
    }

    #[test]
    fn level_filter() {
        assert_eq!(levels("error"), ["ERROR"]);
        assert_eq!(levels("warn"), ["ERROR", "WARN"]);
        assert_eq!(levels(""), ["ERROR", "WARN", "INFO"]);
    }
}
