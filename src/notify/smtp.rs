//! SMTP: an email per event. Port 465 uses implicit TLS, 25 STARTTLS if offered (local relays), any other port STARTTLS (required).
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message as Email, Tokio1Executor,
    transport::smtp::{
        authentication::Credentials,
        client::{Tls, TlsParameters},
    },
};

use super::{Config, Field, Group, Kind, Message, field};

pub const KIND: Kind = Kind {
    key: "smtp",
    label: "Email (SMTP)",
    group: Group::Message,
    fields: &[
        Field { key: "host", label: "Server", placeholder: "smtp.example.com", help: "", secret: false, required: true },
        Field {
            key: "port",
            label: "Port",
            placeholder: "587",
            help: "465 for TLS, 25 for a local server (TLS if offered, certificate not checked, so only use it for trusted servers), otherwise STARTTLS. Blank means 587.",
            secret: false,
            required: false,
        },
        Field { key: "username", label: "Username", placeholder: "", help: "Leave blank if the server needs no login.", secret: false, required: false },
        Field { key: "password", label: "Password", placeholder: "", help: "", secret: true, required: false },
        Field { key: "from", label: "From address", placeholder: "zuppa@example.com", help: "Sent as Zuppa <this address>.", secret: false, required: true },
        Field { key: "to", label: "To", placeholder: "you@example.com", help: "", secret: false, required: true },
    ],
};

pub async fn send(cfg: &Config, m: &Message<'_>) -> anyhow::Result<()> {
    let host = field(cfg, "host")?;
    let from = lettre::message::Mailbox::new(Some("Zuppa".into()), field(cfg, "from")?.parse()?);
    let to = field(cfg, "to")?.parse()?;
    let port: u16 = match cfg.get("port").map(|p| p.trim()).filter(|p| !p.is_empty()) {
        Some(p) => p.parse().map_err(|_| anyhow::anyhow!("port must be a number"))?,
        None => 587,
    };
    let mut smtp = match port {
        465 => AsyncSmtpTransport::<Tokio1Executor>::relay(host)?,
        // Local relays usually have self-signed certs: keep encryption, skip verification.
        25 => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host).tls(Tls::Opportunistic(
            TlsParameters::builder(host.into()).dangerous_accept_invalid_certs(true).dangerous_accept_invalid_hostnames(true).build()?,
        )),
        _ => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host)?,
    }
    .port(port)
    .timeout(Some(std::time::Duration::from_secs(10)));
    if let Ok(user) = field(cfg, "username") {
        smtp = smtp.credentials(Credentials::new(user.into(), cfg.get("password").cloned().unwrap_or_default()));
    }
    let email = Email::builder().from(from).to(to).subject(m.title).body(m.body.to_owned())?;
    smtp.build().send(email).await?;
    Ok(())
}
