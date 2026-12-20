//! ntfy (ntfy.sh or self-hosted): POST the message to the topic URL.
use super::{Config, Field, Group, Kind, Message, check, field};

pub const KIND: Kind = Kind {
    key: "ntfy",
    label: "ntfy",
    group: Group::Message,
    fields: &[
        Field { key: "url", label: "Topic URL", placeholder: "https://ntfy.sh/my-zuppa", help: "Server address and topic.", secret: false, required: true },
        Field { key: "token", label: "Access token", placeholder: "Optional", help: "Only for protected topics.", secret: true, required: false },
    ],
};

pub async fn send(http: &reqwest::Client, cfg: &Config, m: &Message<'_>) -> anyhow::Result<()> {
    let tag = match m.event {
        "grabbed" => "arrow_down",
        "imported" => "white_check_mark",
        "upgrade" => "arrow_up",
        "attention" => "warning",
        _ => "bell",
    };
    let mut req = http.post(field(cfg, "url")?).header("Title", m.title).header("Tags", tag).body(m.body.to_owned());
    if let Ok(token) = field(cfg, "token") {
        req = req.bearer_auth(token);
    }
    check(req.send().await?).await
}
