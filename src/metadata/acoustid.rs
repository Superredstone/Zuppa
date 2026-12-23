//! AcoustID: audio fingerprints via `fpcalc` (Chromaprint) and the lookup web service.
use anyhow::Context;
use serde::Deserialize;
use std::{sync::LazyLock, time::Duration};
use tokio::{
    sync::Mutex,
    time::{Instant, sleep_until},
};

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("Zuppa/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(20))
        .build()
        .expect("reqwest client")
});
/// AcoustID allows 3 requests per second.
static LAST: Mutex<Option<Instant>> = Mutex::const_new(None);

/// Runs `fpcalc -json`; returns (duration in seconds, fingerprint).
pub async fn fingerprint(path: &str) -> std::io::Result<(i32, String)> {
    #[derive(Deserialize)]
    struct Out {
        duration: f64,
        fingerprint: String,
    }
    let out = tokio::process::Command::new("fpcalc").arg("-json").arg(path).output().await?;
    if !out.status.success() {
        return Err(std::io::Error::other(String::from_utf8_lossy(&out.stderr).trim().to_owned()));
    }
    let o: Out = serde_json::from_slice(&out.stdout).map_err(std::io::Error::other)?;
    Ok((o.duration.round() as i32, o.fingerprint))
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    results: Vec<Res>,
    error: Option<ApiError>,
}
#[derive(Deserialize)]
struct ApiError {
    code: i32,
    message: String,
}
#[derive(Deserialize)]
struct Res {
    score: f32,
    #[serde(default)]
    recordings: Vec<Recording>,
}
#[derive(Deserialize)]
struct Recording {
    #[serde(default)]
    releasegroups: Vec<Id>,
}
#[derive(Deserialize)]
struct Id {
    id: String,
}

/// Best result's score and the MusicBrainz release-group IDs (lowercase) its recordings appear on.
/// (0.0, []) when AcoustID knows nothing about the fingerprint.
fn best(r: Response) -> (f32, Vec<String>) {
    let Some(top) = r.results.into_iter().max_by(|a, b| a.score.total_cmp(&b.score)) else { return (0.0, vec![]) };
    let mut ids: Vec<String> =
        top.recordings.into_iter().flat_map(|r| r.releasegroups).map(|g| g.id.to_lowercase()).collect();
    ids.sort();
    ids.dedup();
    (top.score, ids)
}

/// `Ok(Err(reason))` when AcoustID rejected this file's data; any other error would hit every file.
fn outcome(r: Response) -> anyhow::Result<Result<(f32, Vec<String>), String>> {
    match r.error {
        // Missing parameter (a duration of 0 counts as one), invalid fingerprint, invalid duration, request too large.
        Some(e) if matches!(e.code, 2 | 3 | 8 | 19) => Ok(Err(e.message)),
        Some(e) => anyhow::bail!("AcoustID: {}", e.message),
        None => Ok(Ok(best(r))),
    }
}

/// The best match, or `Ok(Err(reason))` when AcoustID rejects this file's fingerprint or duration.
pub async fn lookup(key: &str, duration: i32, fingerprint: &str) -> anyhow::Result<Result<(f32, Vec<String>), String>> {
    {
        let mut last = LAST.lock().await;
        if let Some(t) = *last {
            sleep_until(t + Duration::from_millis(334)).await;
        }
        *last = Some(Instant::now());
    }
    let duration = duration.to_string();
    // POST form: fingerprints are too long for a query string.
    let r: Response = HTTP
        .post("https://api.acoustid.org/v2/lookup")
        .form(&[
            ("client", key),
            ("duration", &duration),
            ("fingerprint", fingerprint),
            ("meta", "recordings releasegroups"),
            ("format", "json"),
        ])
        .send()
        .await
        .context("Could not reach AcoustID")?
        .json()
        .await?;
    outcome(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn best_picks_top_result_and_collects_release_groups() {
        let r: Response = serde_json::from_str(
            r#"{"status":"ok","results":[
                {"id":"a","score":0.4,"recordings":[{"id":"r0","releasegroups":[{"id":"OTHER"}]}]},
                {"id":"b","score":0.95,"recordings":[
                    {"id":"r1","releasegroups":[{"id":"AAA"},{"id":"bbb"}]},
                    {"id":"r2","releasegroups":[{"id":"aaa"}]},
                    {"id":"r3"}]}]}"#,
        )
        .unwrap();
        assert_eq!(best(r), (0.95, vec!["aaa".into(), "bbb".into()]));
        let empty: Response = serde_json::from_str(r#"{"status":"ok","results":[]}"#).unwrap();
        assert_eq!(best(empty), (0.0, vec![]));
    }

    #[test]
    fn only_errors_about_the_file_are_rejections() {
        let answer = |code: i32| {
            let json = format!(r#"{{"status":"error","error":{{"code":{code},"message":"nope"}}}}"#);
            outcome(serde_json::from_str(&json).unwrap())
        };
        for code in [2, 3, 8, 19] {
            assert_eq!(answer(code).unwrap(), Err("nope".into()), "code {code}");
        }
        for code in [4, 5, 13, 14] {
            assert!(answer(code).is_err(), "code {code}");
        }
    }
}
