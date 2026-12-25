pub mod qbittorrent;
pub mod slskd;
pub mod torrent_file;
pub mod torznab;
pub mod ytdlp;

use anyhow::{Context, bail};
use qbittorrent::{Qbit, Torrent, link_rows, unneeded_tags};
use slskd::Slskd;
use sqlx::PgPool;
use std::collections::HashMap;
use torrent_file::Resolved;

/// A `download_clients` row. To add a kind (e.g. slskd): extend the migration's CHECK, `KINDS`, and the matches below.
#[derive(sqlx::FromRow, Clone)]
pub struct ClientRow {
    pub id: i64,
    pub kind: String,
    pub name: String,
    pub url: String,
    pub username: String,
    pub password: String,
    pub enabled: bool,
}

/// A failure of a download client or indexer rather than of the request, for errors that carry no `reqwest::Error`.
#[derive(Debug)]
pub struct Outside(pub String);

impl Outside {
    pub fn from_error(e: anyhow::Error) -> Self {
        Self(format!("{e:#}"))
    }
}

impl std::fmt::Display for Outside {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Outside {}

/// A service's address for messages, without the login or API key a user may have put in it.
pub fn shown(url: &str) -> String {
    let Ok(mut u) = reqwest::Url::parse(url) else { return "its address".into() };
    let _ = u.set_username("");
    let _ = u.set_password(None);
    u.set_query(None);
    u.set_fragment(None);
    u.into()
}

/// (kind, label) for the settings form.
pub const KINDS: &[(&str, &str)] = &[("qbittorrent", "qBittorrent"), ("slskd", "slskd (Soulseek)"), ("ytdlp", "yt-dlp (YouTube Music)")];

/// A logged-in client.
pub enum Client {
    Qbit(Qbit),
    Slskd(Slskd),
    /// Runs inside Zuppa, so there is nothing to log in to.
    Ytdlp,
}

impl ClientRow {
    pub async fn all(db: &PgPool) -> sqlx::Result<Vec<Self>> {
        sqlx::query_as("SELECT * FROM download_clients ORDER BY id").fetch_all(db).await
    }

    pub async fn enabled(db: &PgPool) -> sqlx::Result<Vec<Self>> {
        Ok(Self::all(db).await?.into_iter().filter(|c| c.enabled).collect())
    }

    pub async fn connect(&self) -> anyhow::Result<Client> {
        match self.kind.as_str() {
            "qbittorrent" => Ok(Client::Qbit(Qbit::login(&self.url, &self.username, &self.password).await.map_err(Outside::from_error)?)),
            "slskd" => Ok(Client::Slskd(Slskd::login(self.id, &self.url, &self.username, &self.password).await.map_err(Outside::from_error)?)),
            "ytdlp" => Ok(Client::Ytdlp),
            k => bail!("unknown download client kind {k}"),
        }
    }

    /// Whether this client takes torrent links (Torznab results).
    pub fn takes_torrents(&self) -> bool {
        self.kind == "qbittorrent"
    }
}

impl Client {
    pub async fn version(&self) -> anyhow::Result<String> {
        match self {
            Client::Qbit(q) => q.version().await,
            Client::Slskd(c) => c.version().await,
            Client::Ytdlp => ytdlp::version().await,
        }
    }

    /// Items Zuppa added, newest first.
    pub async fn items(&self, db: &PgPool, client_id: i64) -> anyhow::Result<Vec<Torrent>> {
        match self {
            Client::Qbit(q) => {
                // Torrents first: a grab saves its row before the torrent is added.
                let mut torrents = q.torrents().await?;
                link_rows(&mut torrents, &torrent_rows(db, client_id).await?);
                Ok(torrents)
            }
            Client::Slskd(c) => {
                let rows: Vec<(i64, String)> =
                    sqlx::query_as("SELECT id, link FROM downloads WHERE client_id = $1 AND link LIKE 'slskd:%'").bind(client_id).fetch_all(db).await?;
                let wanted: HashMap<_, _> =
                    rows.iter().filter_map(|(id, l)| slskd::parse_link(l).map(|(_, u, d)| ((u.to_owned(), d.to_owned()), *id))).collect();
                c.items(&wanted).await
            }
            Client::Ytdlp => ytdlp::items(db, client_id).await,
        }
    }

    /// Sends `link` for download `id`; `torrent` is what a torrent link resolved to. A torrent the client already holds
    /// for no other download is taken over, as it would refuse to add it again; it is imported like a new one.
    /// One that can't finish by itself is refused and left as it is.
    pub async fn add(&self, db: &PgPool, client_id: i64, id: i64, link: &str, torrent: Option<&Resolved>) -> anyhow::Result<()> {
        match self {
            Client::Qbit(q) => {
                let torrent = torrent.context("Not a torrent")?;
                let mut held = q.all().await?;
                held.retain(|t| [&t.infohash_v1, &t.infohash_v2, &t.hash].contains(&&torrent.hash));
                let mut others = torrent_rows(db, client_id).await?;
                others.retain(|(row, _)| *row != id);
                link_rows(&mut held, &others);
                let Some(t) = held.iter().find(|t| t.download_id.is_none()) else { return q.add(torrent).await };
                // These never finish by themselves; not restarted, as the user may have stopped it on purpose.
                let why = match t.state.as_str() {
                    "missingFiles" => "its files are missing",
                    "error" => "it has an error",
                    "pausedDL" | "stoppedDL" => "it was stopped before it finished",
                    _ => return q.adopt(t).await,
                };
                bail!("qBittorrent already has this torrent, but {why}. Resume or remove it there, then try again")
            }
            Client::Slskd(c) => c.add(link).await,
            Client::Ytdlp => ytdlp::add(db, id, link).await,
        }
    }

    /// Forgets download `id` but leaves it on the client; slskd items carry no mark to take off.
    pub async fn release(&self, db: &PgPool, client_id: i64, id: i64) -> anyhow::Result<()> {
        match self {
            Client::Qbit(q) => match self.item(db, client_id, id).await? {
                Some(t) => q.untag(&t).await,
                None => Ok(()),
            },
            Client::Slskd(_) => Ok(()),
            // Without its row nothing would ever use the files.
            Client::Ytdlp => ytdlp::remove(db, id).await,
        }
    }

    /// Takes download `id` (sent as `link`) off the client; `delete_files` only applies to qBittorrent, as slskd can't delete files and those of yt-dlp always go.
    pub async fn remove(&self, db: &PgPool, client_id: i64, id: i64, link: &str, delete_files: bool) -> anyhow::Result<()> {
        match self {
            Client::Qbit(q) => match self.item(db, client_id, id).await? {
                Some(t) => q.remove(&t, delete_files).await,
                None => Ok(()),
            },
            Client::Slskd(c) => c.remove(link).await,
            Client::Ytdlp => ytdlp::remove(db, id).await,
        }
    }

    /// Download `id` as the client holds it.
    pub async fn item(&self, db: &PgPool, client_id: i64, id: i64) -> anyhow::Result<Option<Torrent>> {
        Ok(self.items(db, client_id).await?.into_iter().find(|t| t.download_id == Some(id)))
    }

    /// Saves the hash of torrents still known by a `zuppa:<id>` tag, then deletes those tags.
    pub async fn drop_old_tags(&self, db: &PgPool, client_id: i64) -> anyhow::Result<()> {
        let Client::Qbit(q) = self else { return Ok(()) };
        let tags = q.tags().await?;
        let mut torrents = q.all().await?;
        link_rows(&mut torrents, &torrent_rows(db, client_id).await?);
        for t in &torrents {
            if let Some(id) = t.download_id {
                sqlx::query("UPDATE downloads SET hash = $2 WHERE id = $1 AND hash = ''").bind(id).bind(t.info_hash()).execute(db).await?;
            }
        }
        let old = unneeded_tags(tags, &torrents);
        if !old.is_empty() {
            q.delete_tags(&old).await?;
            tracing::info!("deleted {} old zuppa:<id> tags from qBittorrent", old.len());
        }
        Ok(())
    }
}

/// The client a link was found by, when only that one can download it; torrents go to any.
pub fn link_client(link: &str) -> Option<i64> {
    slskd::parse_link(link).map(|l| l.0).or_else(|| ytdlp::parse_link(link).map(|l| l.0))
}

/// (id, hash) of the torrents sent to this client, or to one since removed from Zuppa (it may be this one, added again).
pub async fn torrent_rows(db: &PgPool, client_id: i64) -> sqlx::Result<Vec<(i64, String)>> {
    sqlx::query_as("SELECT id, hash FROM downloads WHERE (client_id = $1 OR client_id IS NULL) AND link NOT LIKE 'slskd:%' AND link NOT LIKE 'ytdlp:%'")
        .bind(client_id)
        .fetch_all(db)
        .await
}

#[cfg(test)]
mod tests {
    #[test]
    fn shown_addresses_hold_no_secrets() {
        assert_eq!(super::shown("http://user:pass@host:9/api?apikey=k#x"), "http://host:9/api");
        assert_eq!(super::shown("http://host:8090"), "http://host:8090/");
        assert_eq!(super::shown("http://user:pass@"), "its address");
    }
}
