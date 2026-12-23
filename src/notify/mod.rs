//! Notifications: targets (ntfy, webhook, Discord, ...) told about grabs and imports, and media
//! servers (Jellyfin, Plex, Navidrome) told to rescan when Zuppa changes library files.
//!
//! Adding a kind (Telegram, ...): a file with `KIND` (its form fields) and `send`, one entry in
//! `KINDS` and one arm in `Target::deliver`. The settings form and storage pick the fields up from `KIND`.
use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::{collections::HashMap, sync::LazyLock, time::Duration};

use crate::{AppError, AppState, auth::User, render};

mod discord;
mod jellyfin;
mod navidrome;
mod ntfy;
mod plex;
mod smtp;
mod webhook;

/// One setting of a kind, shown as a form field and stored under `key` in the target's config.
pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    pub placeholder: &'static str,
    pub help: &'static str,
    /// Hidden as a password; a blank submit keeps the saved value.
    pub secret: bool,
    pub required: bool,
}

/// Which settings page a kind lives on.
#[derive(Clone, Copy, PartialEq)]
pub enum Group {
    /// Messages to people, on chosen events (Notifications page).
    Message,
    /// Media servers, told to rescan on `LIBRARY` (Media servers page).
    Media,
}

pub struct Kind {
    pub key: &'static str,
    pub label: &'static str,
    pub group: Group,
    pub fields: &'static [Field],
}

pub const KINDS: &[Kind] = &[ntfy::KIND, discord::KIND, smtp::KIND, webhook::KIND, jellyfin::KIND, plex::KIND, navidrome::KIND];

/// Internal event of media servers: Zuppa added, moved or deleted library files.
const LIBRARY: &str = "library";

/// (key, label) of each event a target can subscribe to.
pub const EVENTS: [(&str, &str); 4] = [
    ("grabbed", "Release sent to a download client"),
    ("imported", "Download imported into the library"),
    ("upgrade", "Upgrade ready to confirm"),
    ("attention", "Download needs a look (check or failed)"),
];

/// What a kind's `send` gets.
pub struct Message<'a> {
    pub event: &'a str,
    pub title: &'a str,
    pub body: &'a str,
}

static HTTP: LazyLock<reqwest::Client> =
    LazyLock::new(|| reqwest::Client::builder().timeout(Duration::from_secs(10)).build().expect("HTTP client"));

/// A `notifications` row.
#[derive(Clone, sqlx::FromRow)]
pub struct Target {
    pub id: i64,
    pub name: String,
    pub kind: String,
    /// JSON object of the kind's fields.
    pub config: String,
    pub events: Vec<String>,
    pub enabled: bool,
}

type Config = HashMap<String, String>;

impl Target {
    fn cfg(&self) -> Config {
        serde_json::from_str(&self.config).unwrap_or_default()
    }

    fn kind(&self) -> Option<&'static Kind> {
        KINDS.iter().find(|k| k.key == self.kind)
    }

    async fn deliver(&self, m: &Message<'_>) -> anyhow::Result<()> {
        let cfg = self.cfg();
        let sent = match self.kind.as_str() {
            "ntfy" => ntfy::send(&HTTP, &cfg, m).await,
            "discord" => discord::send(&HTTP, &cfg, m).await,
            "smtp" => smtp::send(&cfg, m).await,
            "webhook" => webhook::send(&HTTP, &cfg, m).await,
            "jellyfin" => jellyfin::send(&HTTP, &cfg, m).await,
            "plex" => plex::send(&HTTP, &cfg, m).await,
            "navidrome" => navidrome::send(&HTTP, &cfg, m).await,
            other => anyhow::bail!("unknown notification type {other}"),
        };
        sent.map_err(hide_url)
    }

    async fn all(db: &PgPool) -> Result<Vec<Target>, sqlx::Error> {
        sqlx::query_as("SELECT id, name, kind, config, events, enabled FROM notifications ORDER BY name").fetch_all(db).await
    }
}

/// A config value, or an error naming the field; for kinds' `send`.
fn field<'a>(cfg: &'a Config, key: &str) -> anyhow::Result<&'a str> {
    cfg.get(key).map(|v| v.trim()).filter(|v| !v.is_empty()).ok_or_else(|| anyhow::anyhow!("{key} is not set"))
}

/// Turns a non-2xx answer into an error with the start of its body.
async fn check(r: reqwest::Response) -> anyhow::Result<()> {
    let status = r.status();
    if status.is_success() {
        return Ok(());
    }
    let body: String = r.text().await.unwrap_or_default().chars().take(200).collect();
    anyhow::bail!("HTTP {status}: {body}")
}

/// Tells every enabled target subscribed to `event`, in the background: a slow or broken target never
/// delays the caller. Failures are retried once after 30s, then only logged.
pub fn send(db: &PgPool, event: &'static str, title: String, body: String) {
    let db = db.clone();
    tokio::spawn(async move {
        let targets = match Target::all(&db).await {
            Ok(t) => t,
            Err(e) => return tracing::warn!("notifications: {e:#}"),
        };
        for t in targets.into_iter().filter(|t| t.enabled && t.events.iter().any(|e| e == event)) {
            let (title, body) = (title.clone(), body.clone());
            tokio::spawn(async move {
                let m = Message { event, title: &title, body: &body };
                if let Err(e) = t.deliver(&m).await {
                    tracing::warn!("notification to {}: {e:#}; retrying in 30s", t.name);
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    if let Err(e) = t.deliver(&m).await {
                        tracing::warn!("notification to {}: {e:#}", t.name);
                    }
                }
            });
        }
    });
}

/// Zuppa changed library files: media servers rescan once things settle, 30s after the last change,
/// so a burst of imports means one rescan.
pub fn library_changed(db: &PgPool) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let me = LAST.fetch_add(1, Ordering::SeqCst) + 1;
    let db = db.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        if LAST.load(Ordering::SeqCst) == me {
            send(&db, LIBRARY, "Library changed".into(), String::new());
        }
    });
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/settings/notifications", get(|u, s, q| page(u, s, q, Group::Message)).post(|u, s, f| save(u, s, f, Group::Message)))
        .route("/settings/notifications/{id}/delete", post(|u, s, p| delete(u, s, p, Group::Message)))
        .route("/settings/media-servers", get(|u, s, q| page(u, s, q, Group::Media)).post(|u, s, f| save(u, s, f, Group::Media)))
        .route("/settings/media-servers/{id}/delete", post(|u, s, p| delete(u, s, p, Group::Media)))
}

/// Page path, title and intro of a group.
fn group_page(g: Group) -> (&'static str, &'static str, &'static str) {
    match g {
        Group::Message => (
            "/settings/notifications",
            "Notifications",
            "Get told when releases are grabbed, imports land, upgrades wait for you or a download needs a look.",
        ),
        Group::Media => (
            "/settings/media-servers",
            "Media servers",
            "Zuppa asks these to rescan after it imports, upgrades or renames files, once things settle for 30 seconds.",
        ),
    }
}

#[derive(Template)]
#[template(path = "settings_notifications.html")]
struct Page {
    user: Option<User>,
    group: Group,
    targets: Vec<Target>,
    /// The form's target; id 0 adds a new one.
    form: Target,
    /// The form's config values (secrets blanked).
    values: Config,
    ok: Option<String>,
    error: Option<String>,
}

impl Page {
    fn kinds(&self) -> Vec<&'static Kind> {
        KINDS.iter().filter(|k| k.group == self.group).collect()
    }

    fn media(&self) -> bool {
        self.group == Group::Media
    }

    fn base(&self) -> &'static str {
        group_page(self.group).0
    }

    fn heading(&self) -> &'static str {
        group_page(self.group).1
    }

    fn intro(&self) -> &'static str {
        group_page(self.group).2
    }

    fn events(&self) -> &'static [(&'static str, &'static str)] {
        &EVENTS
    }

    fn label(&self, kind: &str) -> &'static str {
        KINDS.iter().find(|k| k.key == kind).map_or("Unknown", |k| k.label)
    }

    fn value(&self, kind: &str, field: &Field) -> String {
        if self.form.kind != kind || field.secret {
            return String::new();
        }
        self.values.get(field.key).cloned().unwrap_or_default()
    }

    fn subscribed(&self, event: &str) -> bool {
        self.form.events.iter().any(|e| e == event)
    }

    /// A saved secret exists, so a blank field keeps it.
    fn saved(&self, kind: &str, field: &Field) -> bool {
        self.form.kind == kind && field.secret && self.values.get(field.key).is_some_and(|v| !v.is_empty())
    }
}

fn blank(g: Group) -> Target {
    let kind = KINDS.iter().find(|k| k.group == g).expect("every group has a kind");
    let events = match g {
        Group::Message => EVENTS.iter().map(|(k, _)| k.to_string()).collect(),
        Group::Media => vec![LIBRARY.into()],
    };
    Target { id: 0, name: String::new(), kind: kind.key.into(), config: "{}".into(), events, enabled: true }
}

/// The group's targets: each page lists only its own kinds.
async fn targets(db: &PgPool, g: Group) -> Result<Vec<Target>, sqlx::Error> {
    Ok(Target::all(db).await?.into_iter().filter(|t| t.kind().is_some_and(|k| k.group == g)).collect())
}

#[derive(Deserialize)]
struct EditQuery {
    edit: Option<i64>,
}

async fn page(user: User, State(s): State<AppState>, Query(q): Query<EditQuery>, group: Group) -> Result<Response, AppError> {
    let targets = targets(&s.db, group).await?;
    let form = q.edit.and_then(|id| targets.iter().find(|t| t.id == id).cloned()).unwrap_or_else(|| blank(group));
    let values = form.cfg();
    render(Page { user: Some(user), group, targets, form, values, ok: None, error: None })
}

/// "test" sends a test message with the form as given and stores nothing; "save" adds or updates the target.
/// Fields come as `<kind>.<key>`, so every kind's fields can sit in one form.
async fn save(user: User, State(s): State<AppState>, Form(f): Form<Vec<(String, String)>>, group: Group) -> Result<Response, AppError> {
    let one = |k: &str| f.iter().find(|(n, _)| n == k).map(|(_, v)| v.trim().to_owned()).unwrap_or_default();
    let id: i64 = one("id").parse().unwrap_or(0);
    let stored = Target::all(&s.db).await?.into_iter().find(|t| t.id == id);
    let mut form = Target {
        id,
        name: one("name"),
        kind: one("kind"),
        config: String::new(),
        events: match group {
            Group::Message => f.iter().filter(|(n, _)| n == "events").map(|(_, v)| v.clone()).filter(|e| EVENTS.iter().any(|(k, _)| k == e)).collect(),
            Group::Media => vec![LIBRARY.into()],
        },
        enabled: f.iter().any(|(n, _)| n == "enabled"),
    };
    let mut values = Config::new();
    let mut error = None;
    match form.kind().filter(|k| k.group == group) {
        None => error = Some("Pick a type.".into()),
        Some(kind) => {
            let old = stored.as_ref().filter(|t| t.kind == form.kind).map(Target::cfg).unwrap_or_default();
            for field in kind.fields {
                let mut v = one(&format!("{}.{}", kind.key, field.key));
                if v.is_empty() && field.secret {
                    v = old.get(field.key).cloned().unwrap_or_default();
                }
                if v.is_empty() && field.required && error.is_none() {
                    error = Some(format!("Fill in {}.", field.label));
                }
                values.insert(field.key.into(), v);
            }
        }
    }
    if form.name.is_empty() {
        error = Some("Give it a name.".into());
    }
    form.config = serde_json::to_string(&values)?;
    let mut ok = None;
    if error.is_none() && one("action") == "test" {
        let m = Message { event: "test", title: "Zuppa – test notification", body: "If you can read this, notifications work." };
        match form.deliver(&m).await {
            Ok(()) if group == Group::Media => ok = Some(format!("{} accepted a library rescan.", form.name)),
            Ok(()) => ok = Some(format!("Sent a test notification to {}.", form.name)),
            Err(e) => error = Some(format!("{e:#}")),
        }
    } else if error.is_none() {
        // shortcut: tokens stored in plain text like download client passwords; encrypt at rest if the DB is shared.
        let saved = sqlx::query(
            "INSERT INTO notifications (id, name, kind, config, events, enabled)
             VALUES (CASE WHEN $1 = 0 THEN nextval('notifications_id_seq') ELSE $1 END, $2, $3, $4, $5, $6)
             ON CONFLICT (id) DO UPDATE SET name = $2, kind = $3, config = $4, events = $5, enabled = $6",
        )
        .bind(form.id)
        .bind(&form.name)
        .bind(&form.kind)
        .bind(&form.config)
        .bind(&form.events)
        .bind(form.enabled)
        .execute(&s.db)
        .await;
        match saved {
            Ok(_) => return Ok(Redirect::to(group_page(group).0).into_response()),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => error = Some("Another notification or media server has that name.".into()),
            Err(e) => return Err(e.into()),
        }
    }
    let targets = targets(&s.db, group).await?;
    render(Page { user: Some(user), group, targets, form, values, ok, error })
}

async fn delete(_: User, State(s): State<AppState>, Path(id): Path<i64>, group: Group) -> Result<Response, AppError> {
    sqlx::query("DELETE FROM notifications WHERE id = $1").bind(id).execute(&s.db).await?;
    Ok(Redirect::to(group_page(group).0).into_response())
}

/// Drops the URL from a request error: it can hold a secret (Discord webhook, Navidrome login), and errors reach the logs.
fn hide_url(e: anyhow::Error) -> anyhow::Error {
    match e.downcast::<reqwest::Error>() {
        Ok(e) => e.without_url().into(),
        Err(e) => e,
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn errors_hide_the_url() {
        let e = reqwest::Client::new().get("http://127.0.0.1:1/hook/s3cret").send().await.unwrap_err();
        assert!(e.to_string().contains("s3cret"));
        assert!(!format!("{:#}", super::hide_url(e.into())).contains("s3cret"));
    }

    /// Each kind must have an arm in Target::deliver: with no config it fails on a missing field, not "unknown type".
    #[tokio::test]
    async fn every_kind_has_a_sender() {
        for k in super::KINDS {
            let mut t = super::blank(k.group);
            t.kind = k.key.into();
            let m = super::Message { event: "test", title: "t", body: "b" };
            let e = t.deliver(&m).await.unwrap_err().to_string();
            assert!(e.ends_with("is not set"), "{}: {e}", k.key);
        }
    }
}
