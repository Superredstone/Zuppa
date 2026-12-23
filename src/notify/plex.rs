//! Plex: refresh the music library sections (or the one given) after Zuppa changes files.
use super::{Config, Field, Group, Kind, Message, check, field};

pub const KIND: Kind = Kind {
    key: "plex",
    label: "Plex",
    group: Group::Media,
    fields: &[
        Field { key: "url", label: "Server address", placeholder: "http://plex:32400", help: "", secret: false, required: true },
        Field {
            key: "token",
            label: "Token",
            placeholder: "",
            help: "Your X-Plex-Token (see Plex's \"Finding an authentication token\" article).",
            secret: true,
            required: true,
        },
        Field { key: "section", label: "Library section ID", placeholder: "Blank: every music library", help: "", secret: false, required: false },
    ],
};

#[derive(serde::Deserialize)]
struct Sections {
    #[serde(rename = "MediaContainer")]
    container: Container,
}

#[derive(serde::Deserialize)]
struct Container {
    #[serde(rename = "Directory", default)]
    dirs: Vec<Dir>,
}

#[derive(serde::Deserialize)]
struct Dir {
    key: String,
    #[serde(rename = "type")]
    kind: String,
}

pub async fn send(http: &reqwest::Client, cfg: &Config, _: &Message<'_>) -> anyhow::Result<()> {
    let base = field(cfg, "url")?.trim_end_matches('/').to_owned();
    let token = field(cfg, "token")?;
    let sections = match field(cfg, "section") {
        Ok(s) => vec![s.to_owned()],
        Err(_) => {
            let r = http.get(format!("{base}/library/sections")).header("X-Plex-Token", token).header("Accept", "application/json").send().await?;
            let r = r.error_for_status()?.json::<Sections>().await?;
            // Music libraries are type "artist" in Plex.
            r.container.dirs.into_iter().filter(|d| d.kind == "artist").map(|d| d.key).collect()
        }
    };
    anyhow::ensure!(!sections.is_empty(), "Plex has no music library");
    for s in sections {
        check(http.get(format!("{base}/library/sections/{s}/refresh")).header("X-Plex-Token", token).send().await?).await?;
    }
    Ok(())
}
