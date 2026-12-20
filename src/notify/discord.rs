//! Discord: a channel webhook gets an embed.
use super::{Config, Field, Group, Kind, Message, check, field};

pub const KIND: Kind = Kind {
    key: "discord",
    label: "Discord",
    group: Group::Message,
    fields: &[Field {
        key: "url",
        label: "Webhook URL",
        placeholder: "https://discord.com/api/webhooks/…",
        help: "Channel settings → Integrations → Webhooks → Copy Webhook URL.",
        secret: true,
        required: true,
    }],
};

pub async fn send(http: &reqwest::Client, cfg: &Config, m: &Message<'_>) -> anyhow::Result<()> {
    let color = match m.event {
        "imported" => 0x48c78e,
        "upgrade" => 0x00d1b2,
        "attention" => 0xf14668,
        _ => 0x3e8ed0,
    };
    let body = serde_json::json!({ "username": "Zuppa", "embeds": [{ "title": m.title, "description": m.body, "color": color }] });
    check(http.post(field(cfg, "url")?).json(&body).send().await?).await
}
