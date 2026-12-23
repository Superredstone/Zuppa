use argon2::{
    Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
    password_hash::{SaltString, rand_core::OsRng},
};
use askama::Template;
use axum::{
    Form, Router,
    extract::{FromRequestParts, State},
    http::request::Parts,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use serde::Deserialize;
use std::{
    net::IpAddr,
    time::{Duration, Instant},
};
use uuid::Uuid;

use crate::{AppError, AppState, render};

const COOKIE: &str = "zuppa_session";

pub fn routes() -> Router<AppState> {
    Router::new().route("/login", get(login_page).post(login)).route("/logout", post(logout)).route("/setup", get(setup_page).post(setup))
}

pub struct User {
    pub username: String,
}

impl FromRequestParts<AppState> for User {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> Result<Self, Response> {
        let to_login = || Redirect::to("/login").into_response();
        let token = CookieJar::from_headers(&parts.headers).get(COOKIE).and_then(|c| Uuid::parse_str(c.value()).ok()).ok_or_else(to_login)?;
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT u.username FROM sessions s JOIN users u ON u.id = s.user_id
             WHERE s.token = $1 AND s.expires_at > now()",
        )
        .bind(token)
        .fetch_optional(&s.db)
        .await
        .map_err(|e| AppError::from(e).into_response())?;
        row.map(|(username,)| User { username }).ok_or_else(to_login)
    }
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    user: Option<User>,
    setup: bool,
    error: Option<&'static str>,
}

#[derive(Deserialize)]
struct Credentials {
    username: String,
    password: String,
}

async fn has_users(s: &AppState) -> Result<bool, AppError> {
    Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users)").fetch_one(&s.db).await?)
}

async fn login_page(State(s): State<AppState>) -> Result<Response, AppError> {
    if !has_users(&s).await? {
        return Ok(Redirect::to("/setup").into_response());
    }
    render(LoginPage { user: None, setup: false, error: None })
}

async fn login(
    State(s): State<AppState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: axum::http::HeaderMap,
    jar: CookieJar,
    Form(c): Form<Credentials>,
) -> Result<Response, AppError> {
    let ip = client_ip(peer.ip(), &headers, *TRUST_PROXY);
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT id, password_hash FROM users WHERE username = $1").bind(c.username.trim()).fetch_optional(&s.db).await?;
    let Some((user_id, hash)) = row else {
        return render(LoginPage { user: None, setup: false, error: Some("Wrong username or password.") });
    };
    let now = Instant::now();
    if locked(&FAILS.lock().unwrap(), user_id, ip, now) {
        return render(LoginPage { user: None, setup: false, error: Some("Too many failed attempts. Try again in a minute.") });
    }
    if !tokio::task::spawn_blocking(move || verify(&c.password, &hash)).await? {
        let mut fails = FAILS.lock().unwrap();
        fails.retain(|_, &mut (_, last)| now.duration_since(last) < ACCOUNT_WINDOW);
        let e = fails.entry((user_id, ip)).or_insert((0, now));
        *e = (e.0 + 1, now);
        return render(LoginPage { user: None, setup: false, error: Some("Wrong username or password.") });
    }
    FAILS.lock().unwrap().remove(&(user_id, ip));

    start_session(&s, jar, user_id, "/").await
}

type Fails = std::collections::HashMap<(i64, IpAddr), (u32, Instant)>;

/// Failed logins per (existing user id, client IP): (count, last failure). Entries older than
/// ACCOUNT_WINDOW are pruned on each failure, so the map stays small.
static FAILS: std::sync::LazyLock<std::sync::Mutex<Fails>> = std::sync::LazyLock::new(Default::default);
const MAX_FAILS: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(60);
/// Backstop against many IPs: this many failures on one account within ACCOUNT_WINDOW lock it from everywhere.
const ACCOUNT_MAX: u32 = 100;
const ACCOUNT_WINDOW: Duration = Duration::from_secs(15 * 60);

/// `TRUST_PROXY=true`: take the client IP and scheme from the reverse proxy's `X-Forwarded-For` and `X-Forwarded-Proto`.
static TRUST_PROXY: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("TRUST_PROXY").is_ok_and(|v| v == "true" || v == "1"));

/// After MAX_FAILS wrong passwords from one IP, refuse that IP for LOCKOUT after each further failure;
/// after ACCOUNT_MAX recent failures from any IPs, refuse the account everywhere.
fn locked(fails: &Fails, user_id: i64, ip: IpAddr, now: Instant) -> bool {
    let pair = fails.get(&(user_id, ip)).is_some_and(|&(n, last)| n >= MAX_FAILS && now.duration_since(last) < LOCKOUT);
    let account: u32 = fails.iter().filter(|((u, _), (_, last))| *u == user_id && now.duration_since(*last) < ACCOUNT_WINDOW).map(|(_, (n, _))| n).sum();
    pair || account >= ACCOUNT_MAX
}

/// The socket peer, or with `trust_proxy` the last `X-Forwarded-For` entry (the address our proxy saw).
/// Earlier entries are client-supplied and never trusted.
fn client_ip(peer: IpAddr, headers: &axum::http::HeaderMap, trust_proxy: bool) -> IpAddr {
    if !trust_proxy {
        return peer;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(peer)
}

/// The address this request reached us at, without a trailing slash, for links the user copies.
pub fn base_url(headers: &axum::http::HeaderMap) -> String {
    origin(headers, *TRUST_PROXY)
}

/// `https` only when, with `trust_proxy`, the last `X-Forwarded-Proto` entry (our proxy's) says so.
fn origin(headers: &axum::http::HeaderMap, trust_proxy: bool) -> String {
    let https = trust_proxy
        && headers
            .get_all("x-forwarded-proto")
            .iter()
            .next_back()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("https"));
    let host = headers.get(axum::http::header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost:8080");
    format!("{}://{host}", if https { "https" } else { "http" })
}

/// Creates a session for `user_id`, sets the cookie and redirects to `to`.
async fn start_session(s: &AppState, jar: CookieJar, user_id: i64, to: &str) -> Result<Response, AppError> {
    sqlx::query("DELETE FROM sessions WHERE expires_at < now()").execute(&s.db).await?;
    let token = Uuid::new_v4();
    sqlx::query("INSERT INTO sessions (token, user_id, expires_at) VALUES ($1, $2, now() + interval '30 days')")
        .bind(token)
        .bind(user_id)
        .execute(&s.db)
        .await?;
    // shortcut: browser-session cookie (no Max-Age); add one if users complain about re-login after closing the browser.
    let cookie = Cookie::build((COOKIE, token.to_string())).http_only(true).same_site(SameSite::Lax).path("/");
    Ok((jar.add(cookie), Redirect::to(to)).into_response())
}

async fn logout(State(s): State<AppState>, jar: CookieJar) -> Result<Response, AppError> {
    if let Some(token) = jar.get(COOKIE).and_then(|c| Uuid::parse_str(c.value()).ok()) {
        sqlx::query("DELETE FROM sessions WHERE token = $1").bind(token).execute(&s.db).await?;
    }
    Ok((jar.remove(Cookie::build(COOKIE).path("/")), Redirect::to("/login")).into_response())
}

async fn setup_page(State(s): State<AppState>) -> Result<Response, AppError> {
    if has_users(&s).await? {
        return Ok(Redirect::to("/login").into_response());
    }
    render(LoginPage { user: None, setup: true, error: None })
}

async fn setup(State(s): State<AppState>, jar: CookieJar, Form(c): Form<Credentials>) -> Result<Response, AppError> {
    let username = c.username.trim().to_owned();
    if username.is_empty() || c.password.len() < 8 {
        return render(LoginPage { user: None, setup: true, error: Some("Username is required and the password needs at least 8 characters.") });
    }
    let hash = tokio::task::spawn_blocking(move || hash(&c.password)).await??;
    // Only creates the first user: once anyone exists this inserts nothing, even under a race.
    let id: Option<i64> = sqlx::query_scalar(
        "INSERT INTO users (username, password_hash)
         SELECT $1, $2 WHERE NOT EXISTS (SELECT 1 FROM users) RETURNING id",
    )
    .bind(username)
    .bind(hash)
    .fetch_optional(&s.db)
    .await?;
    match id {
        Some(id) => start_session(&s, jar, id, "/settings/root-folders").await,
        None => Ok(Redirect::to("/login").into_response()),
    }
}

fn hash(password: &str) -> Result<String, argon2::password_hash::Error> {
    Ok(Argon2::default().hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))?.to_string())
}

fn verify(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
}

#[cfg(test)]
mod tests {
    #[test]
    fn hash_roundtrip() {
        let h = super::hash("correct horse").unwrap();
        assert!(super::verify("correct horse", &h));
        assert!(!super::verify("wrong", &h));
        assert!(!super::verify("correct horse", "not a hash"));
    }

    #[test]
    fn lockout_per_ip_and_account() {
        use super::*;
        let now = Instant::now();
        let (a, b): (IpAddr, IpAddr) = ("10.0.0.1".parse().unwrap(), "10.0.0.2".parse().unwrap());
        let mut m = Fails::new();
        m.insert((1, a), (MAX_FAILS - 1, now));
        assert!(!locked(&m, 1, a, now));
        m.insert((1, a), (MAX_FAILS, now));
        assert!(locked(&m, 1, a, now));
        assert!(!locked(&m, 1, a, now + LOCKOUT));
        assert!(!locked(&m, 1, b, now), "another IP still gets in");
        assert!(!locked(&m, 2, a, now), "another account still gets in");
        for i in 0..ACCOUNT_MAX {
            m.insert((1, IpAddr::from([192, 168, (i / 256) as u8, i as u8])), (1, now));
        }
        assert!(locked(&m, 1, b, now), "account ceiling locks every IP");
        assert!(!locked(&m, 1, b, now + ACCOUNT_WINDOW));
    }

    #[test]
    fn client_ip_trusts_only_last_forwarded() {
        let peer: std::net::IpAddr = "172.17.0.1".parse().unwrap();
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-forwarded-for", "6.6.6.6, 1.2.3.4".parse().unwrap());
        assert_eq!(super::client_ip(peer, &h, false), peer);
        assert_eq!(super::client_ip(peer, &h, true), "1.2.3.4".parse::<std::net::IpAddr>().unwrap());
        assert_eq!(super::client_ip(peer, &axum::http::HeaderMap::new(), true), peer);
    }

    #[test]
    fn origin_uses_the_proxys_scheme() {
        let mut h = axum::http::HeaderMap::new();
        h.insert("host", "music.example.com".parse().unwrap());
        assert_eq!(super::origin(&h, true), "http://music.example.com");
        h.insert("x-forwarded-proto", "http, https".parse().unwrap());
        assert_eq!(super::origin(&h, true), "https://music.example.com");
        assert_eq!(super::origin(&h, false), "http://music.example.com");
        h.insert("x-forwarded-proto", "javascript".parse().unwrap());
        assert_eq!(super::origin(&h, true), "http://music.example.com");
    }
}
