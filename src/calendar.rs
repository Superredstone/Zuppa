//! Calendar of monitored albums coming out soon: a page, and an iCal feed calendar apps subscribe to
//! with a secret token in the URL (they can't log in).
use askama::Template;
use axum::{
    Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use chrono::{Duration, NaiveDate, Utc};
use serde::Deserialize;
use sqlx::PgPool;

use crate::{
    AppError, AppState,
    auth::{User, base_url},
    library::{set_setting, setting},
    render,
};

pub fn routes() -> Router<AppState> {
    Router::new().route("/calendar", get(page)).route("/calendar.ics", get(ics)).route("/calendar/token", post(regenerate))
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    mbid: String,
    title: String,
    primary_type: String,
    date: String,
    artist_id: i64,
    artist: String,
}

/// Monitored albums dated on or after `from` (a full `YYYY-MM-DD`). Partial dates (`2027`, `2027-03`)
/// count while their year or month hasn't ended: compared against `from` cut to the same length.
async fn rows(db: &PgPool, from: NaiveDate) -> Result<Vec<Row>, sqlx::Error> {
    sqlx::query_as(
        "SELECT r.id, r.mbid::text AS mbid, r.title, r.primary_type, r.first_release_date AS date,
                a.id AS artist_id, a.name AS artist
         FROM release_groups r JOIN artists a ON a.id = r.artist_id
         WHERE r.monitored AND r.first_release_date <> ''
           AND r.first_release_date >= left($1, length(r.first_release_date))
         ORDER BY r.first_release_date, a.sort_name, r.title",
    )
    .bind(from.format("%Y-%m-%d").to_string())
    .fetch_all(db)
    .await
}

/// Monitored albums still to come, for MCP.
pub(crate) async fn upcoming(db: &PgPool) -> Result<serde_json::Value, sqlx::Error> {
    Ok(rows(db, Utc::now().date_naive())
        .await?
        .into_iter()
        .map(|r| serde_json::json!({ "album_id": r.id, "artist": r.artist, "title": r.title, "type": r.primary_type, "release_date": r.date }))
        .collect())
}

fn full_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

async fn token(db: &PgPool) -> Result<String, sqlx::Error> {
    if let Some(t) = setting(db, "calendar.token").await? {
        return Ok(t);
    }
    let t = uuid::Uuid::new_v4().simple().to_string();
    set_setting(db, "calendar.token", &t).await?;
    Ok(t)
}

pub struct Item {
    pub id: i64,
    pub title: String,
    kind: String,
    pub artist_id: i64,
    pub artist: String,
    /// "Fri 9 Jan" for dated rows, "March 2027" / "2027" for the rest.
    pub when: String,
    /// "in 12 days", empty for undated rows.
    pub until: String,
}

impl Item {
    fn new(r: Row, today: NaiveDate) -> Self {
        let (when, until) = match full_date(&r.date) {
            Some(d) => {
                let until = match (d - today).num_days() {
                    0 => "today".into(),
                    1 => "tomorrow".into(),
                    n => format!("in {n} days"),
                };
                (d.format("%a %-d %b").to_string(), until)
            }
            None => {
                let when = NaiveDate::parse_from_str(&format!("{}-01", r.date), "%Y-%m-%d").map_or(r.date, |d| d.format("%B %Y").to_string());
                (when, String::new())
            }
        };
        Self { id: r.id, title: r.title, kind: r.primary_type, artist_id: r.artist_id, artist: r.artist, when, until }
    }
}

/// The next `max` albums with a full release date, for the home page.
pub(crate) async fn soon(db: &PgPool, max: usize) -> Result<Vec<Item>, sqlx::Error> {
    let today = Utc::now().date_naive();
    Ok(rows(db, today).await?.into_iter().filter(|r| full_date(&r.date).is_some()).take(max).map(|r| Item::new(r, today)).collect())
}

#[derive(Template)]
#[template(path = "calendar.html")]
struct CalendarPage {
    user: Option<User>,
    /// ("January 2027", albums that month)
    months: Vec<(String, Vec<Item>)>,
    undated: Vec<Item>,
    feed: String,
}

async fn page(user: User, State(s): State<AppState>, headers: HeaderMap) -> Result<Response, AppError> {
    let today = Utc::now().date_naive();
    let mut months: Vec<(String, Vec<Item>)> = Vec::new();
    let mut undated = Vec::new();
    for r in rows(&s.db, today).await? {
        let date = full_date(&r.date);
        let i = Item::new(r, today);
        let Some(d) = date else {
            undated.push(i);
            continue;
        };
        let month = d.format("%B %Y").to_string();
        match months.last_mut() {
            Some((m, items)) if *m == month => items.push(i),
            _ => months.push((month, vec![i])),
        }
    }
    let feed = format!("{}/calendar.ics?token={}", base_url(&headers), token(&s.db).await?);
    render(CalendarPage { user: Some(user), months, undated, feed })
}

async fn regenerate(_user: User, State(s): State<AppState>) -> Result<Response, AppError> {
    sqlx::query("DELETE FROM settings WHERE key = 'calendar.token'").execute(&s.db).await?;
    Ok(Redirect::to("/calendar").into_response())
}

#[derive(Deserialize)]
struct Feed {
    token: String,
}

async fn ics(State(s): State<AppState>, Query(q): Query<Feed>) -> Result<Response, AppError> {
    let ok = setting(&s.db, "calendar.token").await?.is_some_and(|t| !t.is_empty() && t == q.token);
    if !ok {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    // A month back so events don't drop out of calendars on release day.
    let rows = rows(&s.db, Utc::now().date_naive() - Duration::days(30)).await?;
    let events: Vec<(String, NaiveDate, String)> =
        rows.into_iter().filter_map(|r| Some((r.mbid, full_date(&r.date)?, format!("{} – {}", r.artist, r.title)))).collect();
    Ok(([(header::CONTENT_TYPE, "text/calendar; charset=utf-8")], calendar(&events)).into_response())
}

/// (uid, day, summary) as an iCalendar document of all-day events.
fn calendar(events: &[(String, NaiveDate, String)]) -> String {
    let esc = |s: &str| s.replace('\\', "\\\\").replace(';', "\\;").replace(',', "\\,").replace('\n', "\\n");
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
    let mut out = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Zuppa//Releases//EN\r\nX-WR-CALNAME:Zuppa releases\r\n");
    for (uid, day, summary) in events {
        let next = *day + Duration::days(1);
        out += &format!(
            "BEGIN:VEVENT\r\nUID:{uid}@zuppa\r\nDTSTAMP:{stamp}\r\nDTSTART;VALUE=DATE:{}\r\nDTEND;VALUE=DATE:{}\r\nSUMMARY:{}\r\nTRANSP:TRANSPARENT\r\nEND:VEVENT\r\n",
            day.format("%Y%m%d"),
            next.format("%Y%m%d"),
            esc(summary)
        );
    }
    out + "END:VCALENDAR\r\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ics_escapes_and_dates() {
        let d = NaiveDate::from_ymd_opt(2027, 1, 31).unwrap();
        let out = calendar(&[("abc".into(), d, "A, B; C\\D".into())]);
        assert!(out.contains("UID:abc@zuppa\r\n"));
        assert!(out.contains("DTSTART;VALUE=DATE:20270131\r\nDTEND;VALUE=DATE:20270201\r\n"));
        assert!(out.contains("SUMMARY:A\\, B\\; C\\\\D\r\n"));
        assert!(out.ends_with("END:VCALENDAR\r\n"));
        assert!(!out.replace("\r\n", "").contains('\n'));
    }
}
