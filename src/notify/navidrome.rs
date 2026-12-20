//! Navidrome or any Subsonic server: start a scan after Zuppa changes files.
use super::{Config, Field, Group, Kind, Message, field};

pub const KIND: Kind = Kind {
    key: "navidrome",
    label: "Navidrome / Subsonic",
    group: Group::Media,
    fields: &[
        Field { key: "url", label: "Server address", placeholder: "http://navidrome:4533", help: "", secret: false, required: true },
        Field { key: "user", label: "Username", placeholder: "", help: "An admin: only admins may start a scan.", secret: false, required: true },
        Field { key: "password", label: "Password", placeholder: "", help: "Sent as a salted hash, not in clear.", secret: true, required: true },
    ],
};

/// Subsonic token auth: t = md5(password + salt), hex.
fn token(password: &str, salt: &str) -> String {
    use md5::{Digest, Md5};
    Md5::digest(format!("{password}{salt}")).iter().map(|b| format!("{b:02x}")).collect()
}

pub async fn send(http: &reqwest::Client, cfg: &Config, _: &Message<'_>) -> anyhow::Result<()> {
    let url = format!("{}/rest/startScan", field(cfg, "url")?.trim_end_matches('/'));
    let (user, password) = (field(cfg, "user")?, field(cfg, "password")?);
    let salt = uuid::Uuid::new_v4().simple().to_string();
    let t = token(password, &salt);
    let r = http.get(url).query(&[("u", user), ("t", &t), ("s", &salt), ("v", "1.16.1"), ("c", "zuppa"), ("f", "json")]).send().await?;
    let body: serde_json::Value = r.error_for_status()?.json().await?;
    // Subsonic answers 200 even on errors; the status is in the body.
    let resp = &body["subsonic-response"];
    match resp["status"].as_str() {
        Some("ok") => Ok(()),
        _ => anyhow::bail!("{}", resp["error"]["message"].as_str().unwrap_or("not a Subsonic server")),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn token_matches_subsonic_example() {
        // From the Subsonic API docs: password "sesame", salt "c19b2d".
        assert_eq!(super::token("sesame", "c19b2d"), "26719a1196d2a940705a59634eb18eab");
    }
}
