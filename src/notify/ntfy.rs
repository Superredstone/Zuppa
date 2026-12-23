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
    // Bytes, not &str: http only takes ASCII strings, and titles have an en dash and accented names.
    let mut req = http.post(field(cfg, "url")?).header("Title", m.title.as_bytes()).header("Tags", tag).body(m.body.to_owned());
    if let Ok(token) = field(cfg, "token") {
        req = req.bearer_auth(token);
    }
    check(req.send().await?).await
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn sends_titles_that_are_not_ascii() {
        let title = "Imported: Björk – Homogenic";
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = super::Config::from([("url".into(), format!("http://{}/topic", server.local_addr().unwrap()))]);
        let got = tokio::spawn(async move {
            let (mut s, _) = server.accept().await.unwrap();
            let mut got = Vec::new();
            while !got.ends_with(b"the body") {
                assert_ne!(s.read_buf(&mut got).await.unwrap(), 0, "closed early");
            }
            s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await.unwrap();
            String::from_utf8(got).unwrap()
        });
        let m = super::Message { event: "imported", title, body: "the body" };
        super::send(&reqwest::Client::new(), &cfg, &m).await.unwrap();
        assert!(got.await.unwrap().contains(&format!("title: {title}\r\n")));
    }
}
