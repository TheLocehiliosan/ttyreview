use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::header::HeaderMap;
use reqwest::Client;
use scraper::{Html, Selector};

/// Shared HTTP client with a polite User-Agent.
pub fn http_client() -> Result<Client> {
    http_client_with_ua(concat!("ttyreview/", env!("CARGO_PKG_VERSION")))
}

/// HTTP client with a custom User-Agent.
pub fn http_client_with_ua(ua: &str) -> Result<Client> {
    Client::builder()
        .user_agent(ua)
        .redirect(reqwest::redirect::Policy::limited(10))
        // Keep connect short: unreachable regional hosts (e.g. us.hardfought.org)
        // otherwise stall every search for the full timeout.
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()
        .context("building HTTP client")
}

pub fn looks_like_cloudflare_challenge(status: reqwest::StatusCode, body: &str) -> bool {
    let code = status.as_u16();
    (code == 403 || code == 503 || !status.is_success())
        && (body.contains("Just a moment")
            || body.contains("cf-browser-verification")
            || body.contains("cf-challenge")
            || body.contains("Enable JavaScript and cookies to continue"))
}

pub async fn fetch_text(client: &Client, url: &str) -> Result<String> {
    fetch_text_with_headers(client, url, None).await
}

/// GET text, optionally overriding request headers (e.g. Cookie + User-Agent for NAO browse).
pub async fn fetch_text_with_headers(
    client: &Client,
    url: &str,
    extra_headers: Option<&HeaderMap>,
) -> Result<String> {
    let mut req = client.get(url);
    if let Some(headers) = extra_headers {
        req = req.headers(headers.clone());
    }
    let resp = req.send().await.with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    let text = resp.text().await.with_context(|| format!("body {url}"))?;
    if looks_like_cloudflare_challenge(status, &text) {
        bail!("Cloudflare challenge blocking {url}");
    }
    if !status.is_success() {
        bail!("HTTP {status} for {url}");
    }
    Ok(text)
}

pub async fn fetch_bytes(client: &Client, url: &str) -> Result<Vec<u8>> {
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("HTTP {status} for {url}");
    }
    let bytes = resp
        .bytes()
        .await
        .with_context(|| format!("bytes {url}"))?;
    Ok(bytes.to_vec())
}

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub href: String,
    pub size_bytes: Option<u64>,
}

/// Parse Apache-style or simple HTML directory indexes for ttyrec links.
pub fn parse_directory_index(html: &str, base_url: &str) -> Result<Vec<DirEntry>> {
    let doc = Html::parse_document(html);
    let sel = Selector::parse("a").unwrap();
    let base = url::Url::parse(base_url).with_context(|| format!("base URL {base_url}"))?;
    let mut out = Vec::new();

    for a in doc.select(&sel) {
        let href = match a.value().attr("href") {
            Some(h) => h,
            None => continue,
        };
        if href == "../" || href.starts_with('?') || href.starts_with('/') && href.matches('/').count() < 2 {
            // keep absolute ttyrec URLs; skip parent
        }
        if href == "../" || href == "./" {
            continue;
        }
        let name = a.text().collect::<String>().trim().to_string();
        let label = if name.is_empty() {
            href.trim_end_matches('/').rsplit('/').next().unwrap_or(href).to_string()
        } else {
            name
        };
        if !is_ttyrec_name(&label) && !is_ttyrec_name(href) {
            continue;
        }
        let abs = base
            .join(href)
            .with_context(|| format!("join {base_url} + {href}"))?
            .to_string();
        out.push(DirEntry {
            name: label,
            href: abs,
            size_bytes: None,
        });
    }
    Ok(out)
}

pub fn is_ttyrec_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains(".ttyrec")
}

/// Parse timestamps from common ttyrec filenames:
/// `2026-11-07.00:15:12.732.ttyrec.gz`
pub fn parse_ttyrec_timestamp(name: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::{NaiveDateTime, TimeZone, Utc};
    let base = name
        .trim_end_matches(".gz")
        .trim_end_matches(".bz2")
        .trim_end_matches(".xz")
        .trim_end_matches(".ttyrec");
    // 2026-11-07.00:15:12.732 or 2026-11-07.00:15:12
    let formats = ["%Y-%m-%d.%H:%M:%S%.f", "%Y-%m-%d.%H:%M:%S"];
    for fmt in formats {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(base, fmt) {
            return Some(Utc.from_utc_datetime(&ndt));
        }
    }
    None
}
