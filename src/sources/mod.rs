pub mod qbittorrent;
pub mod torznab;

use anyhow::bail;
use qbittorrent::{Qbit, Torrent};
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
pub const KINDS: &[(&str, &str)] = &[("qbittorrent", "qBittorrent")];

/// A logged-in client.
pub enum Client {
    Qbit(Qbit),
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
        }
    }

    /// Items Zuppa added, newest first.
    pub async fn items(&self) -> anyhow::Result<Vec<Torrent>> {
        match self {
            Client::Qbit(q) => q.torrents().await,
        }
    }

    pub async fn add(&self, link: &str, download_id: i64) -> anyhow::Result<()> {
        match self {
            Client::Qbit(q) => q.add(link, download_id).await,
        }
    }
}
