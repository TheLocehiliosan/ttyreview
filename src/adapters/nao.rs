use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use reqwest::Client;
use scraper::{Html, Selector};

use crate::adapters::{ArchivePage, ServerAdapter};
use crate::httputil::{
    fetch_text, is_ttyrec_name, parse_directory_index, parse_ttyrec_timestamp,
};
use crate::nao_browse;
use crate::recording::{Recording, RecordingSource};

const CF_HINT: &str =
    "NAO archive browse blocked by Cloudflare (complete the check in the Chromium window, or set nao_archive_enabled = false).";

pub struct NaoAdapter {
    recent: bool,
    archive: bool,
}

impl NaoAdapter {
    pub fn new(recent: bool, archive: bool) -> Self {
        Self { recent, archive }
    }

    fn first_letter(player: &str) -> String {
        player
            .chars()
            .next()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "_".into())
    }

    fn userdata_urls(player: &str) -> Vec<String> {
        let letter = Self::first_letter(player);
        let lower = letter.to_lowercase();
        let upper = letter.to_uppercase();
        let mut urls = vec![format!(
            "https://www.alt.org/nethack/userdata/{lower}/{player}/ttyrec/"
        )];
        if upper != lower {
            urls.push(format!(
                "https://www.alt.org/nethack/userdata/{upper}/{player}/ttyrec/"
            ));
        }
        urls
    }

    fn recording_from_url(
        player: &str,
        url: &str,
        name: &str,
        size: Option<u64>,
        source: RecordingSource,
    ) -> Option<Recording> {
        let started_at = parse_ttyrec_timestamp(name).unwrap_or_else(Utc::now);
        Some(Recording {
            server: "nao".into(),
            region: None,
            game: "NetHack".into(),
            player: player.to_string(),
            started_at,
            size_bytes: size,
            download_url: url.to_string(),
            cache_key: format!("nao|{url}"),
            source,
        })
    }
}

#[async_trait]
impl ServerAdapter for NaoAdapter {
    fn name(&self) -> &str {
        "nao"
    }

    async fn list_recent(&self, client: &Client, player: &str) -> Result<Vec<Recording>> {
        if !self.recent {
            return Ok(vec![]);
        }
        let mut out = Vec::new();
        let mut last_err: Option<anyhow::Error> = None;
        for url in Self::userdata_urls(player) {
            match fetch_text(client, &url).await {
                Ok(html) => {
                    let entries = parse_directory_index(&html, &url)?;
                    for e in entries {
                        if let Some(r) = Self::recording_from_url(
                            player,
                            &e.href,
                            &e.name,
                            e.size_bytes,
                            RecordingSource::Recent,
                        ) {
                            out.push(r);
                        }
                    }
                    last_err = None;
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        if out.is_empty() {
            if let Some(e) = last_err {
                // 404 = no recent dir; treat as empty rather than hard fail.
                let msg = format!("{e:#}");
                if msg.contains("404") {
                    return Ok(vec![]);
                }
                return Err(e).context("NAO recent userdata");
            }
        }
        Ok(out)
    }

    async fn list_archive(
        &self,
        client: &Client,
        player: &str,
        page: u32,
    ) -> Result<ArchivePage> {
        if !self.archive {
            return Ok(ArchivePage {
                recordings: vec![],
                next_page: None,
                warning: None,
            });
        }
        // Prefer getoldttyrec.php (no Cloudflare). browsettyrec.php is often CF-gated.
        if page > 1 {
            // getoldttyrec has no paging in the classic UI; empty subsequent pages.
            return Ok(ArchivePage {
                recordings: vec![],
                next_page: None,
                warning: None,
            });
        }

        let mut recordings = Vec::new();
        let mut warning: Option<String> = None;

        // getoldttyrec.php POST (no Chromium).
        let resp = client
            .post("https://www.alt.org/nethack/getoldttyrec.php")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(format!(
                "player={}&submit=Search",
                urlencoding_encode(player)
            ))
            .send()
            .await
            .context("POST getoldttyrec.php")?;
        let status = resp.status();
        let html = resp.text().await.context("getoldttyrec body")?;
        if status.is_success() && !html.contains("Just a moment") {
            recordings.extend(parse_nao_links(player, &html, RecordingSource::Archive)?);
        }

        // browsettyrec.php via Chromium CDP (handles Cloudflare in-browser).
        let browse_url = format!(
            "https://www.alt.org/nethack/browsettyrec.php?player={}",
            urlencoding_encode(player)
        );
        let browse_result = fetch_browse(client, &browse_url).await;

        match browse_result {
            Ok(html) => {
                let extra = parse_nao_links(player, &html, RecordingSource::Archive)?;
                for r in extra {
                    if let Some(existing) = recordings.iter_mut().find(|x| x.is_same_recording(&r))
                    {
                        if r.prefer_over(existing) {
                            *existing = r;
                        }
                    } else {
                        recordings.push(r);
                    }
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                let is_cf = msg.contains("Cloudflare") || msg.contains("clearance");
                if is_cf {
                    warning = Some(CF_HINT.to_string());
                } else if recordings.is_empty() {
                    return Err(e).context("NAO archive browse");
                } else {
                    warning = Some(format!("NAO browsettyrec skipped: {msg}"));
                }
            }
        }

        Ok(ArchivePage {
            recordings,
            next_page: None,
            warning,
        })
    }
}

async fn fetch_browse(client: &Client, browse_url: &str) -> Result<String> {
    // Chromium CDP for browsettyrec: wait for any CF challenge, then scrape.
    // Falls back to plain HTTP only if no browser is available.
    match nao_browse::fetch_browse_html(browse_url).await {
        Ok(html) => Ok(html),
        Err(cdp_err) => {
            let msg = format!("{cdp_err:#}");
            if msg.contains("no Chromium-based browser") {
                fetch_text(client, browse_url).await
            } else {
                Err(cdp_err)
            }
        }
    }
}

fn urlencoding_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn parse_nao_links(
    player: &str,
    html: &str,
    source: RecordingSource,
) -> Result<Vec<Recording>> {
    let doc = Html::parse_document(html);
    let sel = Selector::parse("a").unwrap();
    let mut out = Vec::new();
    for a in doc.select(&sel) {
        let href = match a.value().attr("href") {
            Some(h) => h,
            None => continue,
        };
        let text = a.text().collect::<String>();
        let name = if is_ttyrec_name(&text) {
            text.trim().to_string()
        } else if is_ttyrec_name(href) {
            href.rsplit('/').next().unwrap_or(href).to_string()
        } else if href.contains("ttyrec") || href.contains("s3") {
            text.trim().to_string()
        } else {
            continue;
        };
        let abs = if href.starts_with("http") {
            href.to_string()
        } else {
            url::Url::parse("https://www.alt.org/")
                .unwrap()
                .join(href)
                .map(|u| u.to_string())
                .unwrap_or_else(|_| href.to_string())
        };
        if !(abs.contains("ttyrec") || is_ttyrec_name(&name) || abs.contains("s3.amazonaws")) {
            continue;
        }
        // Prefer direct download links when label is "dl"
        let label = if text.trim() == "dl" {
            abs.rsplit('/').next().unwrap_or("recording.ttyrec.gz").to_string()
        } else if name.is_empty() {
            continue;
        } else {
            name
        };
        if let Some(r) = NaoAdapter::recording_from_url(player, &abs, &label, None, source) {
            // Skip web player wrappers when a direct .ttyrec URL exists elsewhere — keep all for now.
            if text.trim() != "dl" && abs.contains("trd") && !abs.contains(".ttyrec") {
                continue;
            }
            out.push(r);
        }
    }
    // Dedup by content identity (basename), preferring direct ttyrec URLs.
    let mut deduped: Vec<Recording> = Vec::new();
    for r in out {
        if let Some(existing) = deduped.iter_mut().find(|x| x.is_same_recording(&r)) {
            if r.prefer_over(existing) {
                *existing = r;
            }
        } else {
            deduped.push(r);
        }
    }
    Ok(deduped)
}
