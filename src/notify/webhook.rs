//! Generic webhook: JSON POST for Home Assistant, n8n, scripts.
use super::{Config, Field, Group, Kind, Message, check, field};

pub const KIND: Kind = Kind {
    key: "webhook",
    label: "Webhook (JSON)",
    group: Group::Message,
    fields: &[
        Field {
            key: "url",
            label: "URL",
            placeholder: "https://example.com/hooks/zuppa",
            help: r#"Gets a POST with {"event", "title", "message"}."#,
            secret: false,
            required: true,
        },
        Field { key: "auth", label: "Authorization header", placeholder: "Optional, e.g. Bearer abc123", help: "Sent as is.", secret: true, required: false },
    ],
};

pub async fn send(http: &reqwest::Client, cfg: &Config, m: &Message<'_>) -> anyhow::Result<()> {
    let body = serde_json::json!({ "event": m.event, "title": m.title, "message": m.body });
    let mut req = http.post(field(cfg, "url")?).json(&body);
    if let Ok(auth) = field(cfg, "auth") {
        req = req.header("Authorization", auth);
    }
    check(req.send().await?).await
}
