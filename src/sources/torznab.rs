//! Torznab indexer client (Prowlarr, Jackett): one feed URL plus an API key.
use anyhow::{Context, bail};
use std::time::Duration;

/// Fetches `?t=caps` to check the URL and API key; Torznab reports errors as `<error description="..."/>`, often with HTTP 200.
pub async fn test(url: &str, api_key: &str) -> anyhow::Result<()> {
    let url = url.trim().trim_end_matches('/');
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("The URL must start with http:// or https://");
    }
    let res = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?
        .get(url)
        .query(&[("t", "caps"), ("apikey", api_key)])
        .send()
        .await
        .with_context(|| format!("Could not reach the indexer at {url}"))?;
    let status = res.status();
    check_caps(status.as_u16(), &res.text().await.unwrap_or_default())
}

fn check_caps(status: u16, body: &str) -> anyhow::Result<()> {
    if let Some(desc) = error_description(body) {
        bail!("The indexer answered: {desc}");
    }
    match status {
        200 if body.contains("<caps") => Ok(()),
        200 => bail!("This is not a Torznab feed. Use the indexer's Torznab URL, ending in /api"),
        401 | 403 => bail!("The indexer rejected the API key"),
        code => bail!("The indexer answered HTTP {code}"),
    }
}

// shortcut: string search instead of an XML parser; enough for caps, add quick-xml for search results.
fn error_description(body: &str) -> Option<&str> {
    let rest = &body[body.find("<error")?..];
    let rest = &rest[rest.find("description=\"")? + 13..];
    Some(&rest[..rest.find('"')?])
}

#[cfg(test)]
mod tests {
    #[test]
    fn check_caps_reads_errors_and_feeds() {
        assert!(super::check_caps(200, r#"<?xml version="1.0"?><caps><server title="Prowlarr"/></caps>"#).is_ok());
        let e = super::check_caps(200, r#"<error code="100" description="Invalid API Key"/>"#).unwrap_err();
        assert_eq!(e.to_string(), "The indexer answered: Invalid API Key");
        assert!(super::check_caps(200, "<html>login</html>").unwrap_err().to_string().contains("not a Torznab"));
        assert!(super::check_caps(401, "").unwrap_err().to_string().contains("API key"));
    }
}
