//! Jellyfin / Emby: refresh all libraries after Zuppa changes files.
use super::{Config, Field, Group, Kind, Message, check, field};

pub const KIND: Kind = Kind {
    key: "jellyfin",
    label: "Jellyfin / Emby",
    group: Group::Media,
    fields: &[
        Field { key: "url", label: "Server address", placeholder: "http://jellyfin:8096", help: "", secret: false, required: true },
        Field { key: "key", label: "API key", placeholder: "", help: "Dashboard → API Keys → +.", secret: true, required: true },
    ],
};

pub async fn send(http: &reqwest::Client, cfg: &Config, _: &Message<'_>) -> anyhow::Result<()> {
    let url = format!("{}/Library/Refresh", field(cfg, "url")?.trim_end_matches('/'));
    check(http.post(url).header("X-Emby-Token", field(cfg, "key")?).send().await?).await
}
