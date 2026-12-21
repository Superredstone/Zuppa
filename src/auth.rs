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
use uuid::Uuid;

use crate::{AppError, AppState, render};

const COOKIE: &str = "zuppa_session";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/setup", get(setup_page).post(setup))
}

pub struct User {
    pub username: String,
}

impl FromRequestParts<AppState> for User {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> Result<Self, Response> {
        let to_login = || Redirect::to("/login").into_response();
        let token = CookieJar::from_headers(&parts.headers)
            .get(COOKIE)
            .and_then(|c| Uuid::parse_str(c.value()).ok())
            .ok_or_else(to_login)?;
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
    Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users)")
        .fetch_one(&s.db)
        .await?)
}

async fn login_page(State(s): State<AppState>) -> Result<Response, AppError> {
    if !has_users(&s).await? {
        return Ok(Redirect::to("/setup").into_response());
    }
    render(LoginPage { user: None, setup: false, error: None })
}

async fn login(
    State(s): State<AppState>,
    jar: CookieJar,
    Form(c): Form<Credentials>,
) -> Result<Response, AppError> {
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT id, password_hash FROM users WHERE username = $1")
            .bind(c.username.trim())
            .fetch_optional(&s.db)
            .await?;
    let Some((user_id, hash)) = row else {
        return render(LoginPage { user: None, setup: false, error: Some("Wrong username or password.") });
    };
    let now = std::time::Instant::now();
    if locked(&FAILS.lock().unwrap(), user_id, now) {
        return render(LoginPage { user: None, setup: false, error: Some("Too many failed attempts. Try again in a minute.") });
    }
    if !tokio::task::spawn_blocking(move || verify(&c.password, &hash)).await? {
        let mut fails = FAILS.lock().unwrap();
        let e = fails.entry(user_id).or_insert((0, now));
        *e = (e.0 + 1, now);
        return render(LoginPage { user: None, setup: false, error: Some("Wrong username or password.") });
    }
    FAILS.lock().unwrap().remove(&user_id);

    start_session(&s, jar, user_id, "/").await
}

/// Failed logins per existing user id: (count, last failure). Only real users are keyed, so the map stays small.
static FAILS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<i64, (u32, std::time::Instant)>>> =
    std::sync::LazyLock::new(Default::default);
const MAX_FAILS: u32 = 5;
const LOCKOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// After MAX_FAILS wrong passwords, refuse that user for LOCKOUT after each further failure (~5 guesses a minute).
fn locked(fails: &std::collections::HashMap<i64, (u32, std::time::Instant)>, user_id: i64, now: std::time::Instant) -> bool {
    fails.get(&user_id).is_some_and(|&(n, last)| n >= MAX_FAILS && now.duration_since(last) < LOCKOUT)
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
    let cookie = Cookie::build((COOKIE, token.to_string()))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/");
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

async fn setup(
    State(s): State<AppState>,
    jar: CookieJar,
    Form(c): Form<Credentials>,
) -> Result<Response, AppError> {
    let username = c.username.trim().to_owned();
    if username.is_empty() || c.password.len() < 8 {
        return render(LoginPage {
            user: None,
            setup: true,
            error: Some("Username is required and the password needs at least 8 characters."),
        });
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
        Some(id) => start_session(&s, jar, id, "/setup/clients").await,
        None => Ok(Redirect::to("/login").into_response()),
    }
}

fn hash(password: &str) -> Result<String, argon2::password_hash::Error> {
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))?
        .to_string())
}

fn verify(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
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
    fn lockout_after_max_fails() {
        let now = std::time::Instant::now();
        let mut m = std::collections::HashMap::new();
        m.insert(1, (super::MAX_FAILS - 1, now));
        assert!(!super::locked(&m, 1, now));
        m.insert(1, (super::MAX_FAILS, now));
        assert!(super::locked(&m, 1, now));
        assert!(!super::locked(&m, 1, now + super::LOCKOUT));
        assert!(!super::locked(&m, 2, now));
    }
}
