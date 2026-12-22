pub mod qbittorrent;
pub mod slskd;
pub mod torznab;

use anyhow::bail;
use qbittorrent::{Qbit, Torrent};
use slskd::Slskd;
use std::collections::HashMap;
use sqlx::PgPool;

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

/// (kind, label) for the settings form.
pub const KINDS: &[(&str, &str)] = &[("qbittorrent", "qBittorrent"), ("slskd", "slskd (Soulseek)")];

/// A logged-in client.
pub enum Client {
    Qbit(Qbit),
    Slskd(Slskd),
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
            "qbittorrent" => Ok(Client::Qbit(Qbit::login(&self.url, &self.username, &self.password).await?)),
            "slskd" => Ok(Client::Slskd(Slskd::login(self.id, &self.url, &self.username, &self.password).await?)),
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
        }
    }

    /// Items Zuppa added, newest first.
    pub async fn items(&self, db: &PgPool, client_id: i64) -> anyhow::Result<Vec<Torrent>> {
        match self {
            Client::Qbit(q) => q.torrents().await,
            Client::Slskd(c) => {
                let rows: Vec<(i64, String)> =
                    sqlx::query_as("SELECT id, link FROM downloads WHERE client_id = $1 AND link LIKE 'slskd:%'")
                        .bind(client_id)
                        .fetch_all(db)
                        .await?;
                let wanted: HashMap<_, _> = rows
                    .iter()
                    .filter_map(|(id, l)| slskd::parse_link(l).map(|(_, u, d)| ((u.to_owned(), d.to_owned()), *id)))
                    .collect();
                c.items(&wanted).await
            }
        }
    }

    pub async fn add(&self, link: &str, download_id: i64) -> anyhow::Result<()> {
        match self {
            Client::Qbit(q) => q.add(link, download_id).await,
            Client::Slskd(c) => c.add(link).await,
        }
    }

    /// Forgets download `id` but leaves it on the client; slskd items carry no mark to take off.
    pub async fn release(&self, id: i64) -> anyhow::Result<()> {
        match self {
            Client::Qbit(q) => q.release(id).await,
            Client::Slskd(_) => Ok(()),
        }
    }

    /// Takes download `id` (sent as `link`) off the client; `delete_files` only applies to qBittorrent.
    pub async fn remove(&self, id: i64, link: &str, delete_files: bool) -> anyhow::Result<()> {
        match self {
            Client::Qbit(q) => q.remove(id, delete_files).await,
            Client::Slskd(c) => c.remove(link).await,
        }
    }
}
