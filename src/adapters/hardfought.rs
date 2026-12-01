use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use futures::stream::{FuturesUnordered, StreamExt};
use reqwest::Client;
use scraper::{Html, Selector};

use crate::adapters::{ArchivePage, ServerAdapter};
use crate::httputil::{fetch_text, is_ttyrec_name, parse_ttyrec_timestamp};
use crate::recording::{Recording, RecordingSource};

const HDF_TTYRECS_INDEX: &str = "https://www.hardfought.org/nethack/ttyrecs/";

/// Progress from Hardfought www browse fan-out.
#[derive(Debug)]
pub enum HdfProgress {
    Activity(String),
    /// One game×region browse page finished.
    PageDone,
}

type ProgressFn = Arc<dyn Fn(HdfProgress) + Send + Sync>;

pub struct HardfoughtAdapter {
    games: Vec<String>,
    regions: Vec<String>,
    progress: Option<ProgressFn>,
}

impl HardfoughtAdapter {
    pub fn new(games: Vec<String>, regions: Vec<String>) -> Self {
        Self {
            games,
            regions,
            progress: None,
        }
    }

    pub fn with_progress(
        mut self,
        f: impl Fn(HdfProgress) + Send + Sync + 'static,
    ) -> Self {
        self.progress = Some(Arc::new(f));
        self
    }

    fn emit_activity(&self, msg: String) {
        if let Some(f) = &self.progress {
            f(HdfProgress::Activity(msg));
        }
    }

    fn emit_page_done(&self) {
        if let Some(f) = &self.progress {
            f(HdfProgress::PageDone);
        }
    }

    fn browse_url(game_id: &str, region: &str, player: &str, page: u32) -> String {
        let mut url = format!(
            "https://www.hardfought.org/nh/{game_id}/browsettyrec-{region}.php?player={}",
            urlencoding_encode(player)
        );
        if page > 1 {
            url.push_str(&format!("&s3page={page}"));
        }
        url
    }
}

/// One Hardfought game from the public ttyrecs index.
#[derive(Debug, Clone)]
pub struct HdfGameInfo {
    pub id: String,
    pub name: String,
}

/// Fetch Hardfought's ttyrecs index and resolve each game's browse id via WP page iframes.
pub async fn list_hdf_games(client: &Client) -> Result<Vec<HdfGameInfo>> {
    let index_html = fetch_text(client, HDF_TTYRECS_INDEX).await?;
    let us_pages = parse_index_us_pages(&index_html);

    let mut futs = FuturesUnordered::new();
    for (name, page_url) in us_pages {
        let client = client.clone();
        futs.push(async move {
            let html = fetch_text(&client, &page_url).await?;
            let id = extract_browse_game_id(&html);
            Ok::<_, anyhow::Error>((name, id))
        });
    }

    let mut out = Vec::new();
    while let Some(res) = futs.next().await {
        match res {
            Ok((name, Some(id))) => out.push(HdfGameInfo { id, name }),
            Ok((_, None)) => {}
            Err(_) => {}
        }
    }

    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

fn parse_index_us_pages(html: &str) -> Vec<(String, String)> {
    let doc = Html::parse_document(html);
    let sel = Selector::parse("a").unwrap();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for a in doc.select(&sel) {
        let href = match a.value().attr("href") {
            Some(h) => h,
            None => continue,
        };
        let Some(path) = href
            .strip_prefix("https://www.hardfought.org/nethack/ttyrecs/")
            .or_else(|| href.strip_prefix("/nethack/ttyrecs/"))
        else {
            continue;
        };
        let page = path.trim_end_matches('/');
        if page.is_empty() || page.contains('/') {
            continue;
        }
        if !page.ends_with("-us") {
            continue;
        }
        let name = html_text_decode(&a.text().collect::<String>());
        if name.is_empty() {
            continue;
        }
        let url = format!("https://www.hardfought.org/nethack/ttyrecs/{page}/");
        if seen.insert(name.clone()) {
            out.push((name, url));
        }
    }
    out
}

fn extract_browse_game_id(html: &str) -> Option<String> {
    let doc = Html::parse_document(html);
    let sel = Selector::parse("iframe").unwrap();
    for iframe in doc.select(&sel) {
        let src = iframe.value().attr("src")?;
        // /nh/{id}/browsettyrec-us.php
        let rest = src.strip_prefix("/nh/")?;
        let id = rest.split('/').next()?;
        if !id.is_empty() && rest.contains("browsettyrec") {
            return Some(id.to_string());
        }
    }
    None
}

fn html_text_decode(s: &str) -> String {
    // scraper decodes entities; normalize curly apostrophe to ASCII
    s.trim().replace('\u{2019}', "'")
}

#[async_trait]
impl ServerAdapter for HardfoughtAdapter {
    fn name(&self) -> &str {
        "hardfought"
    }

    /// Hardfought “recent” live userdata lives on regional hosts and is not
    /// queried; all searchable ttyrecs come from www browse pages.
    async fn list_recent(&self, _client: &Client, _player: &str) -> Result<Vec<Recording>> {
        Ok(Vec::new())
    }

    async fn list_archive(
        &self,
        client: &Client,
        player: &str,
        page: u32,
    ) -> Result<ArchivePage> {
        let mut futs = FuturesUnordered::new();
        let mut total = 0usize;

        for game_id in &self.games {
            for region in &self.regions {
                let client = client.clone();
                let url = Self::browse_url(game_id, region, player, page);
                let region = region.clone();
                let game_id = game_id.clone();
                let player = player.to_string();
                total += 1;
                futs.push(async move {
                    let html = fetch_text(&client, &url).await?;
                    let (recs, has_next) =
                        parse_browse_page(&player, &game_id, &region, &html)?;
                    Ok::<_, anyhow::Error>((format!("{region}/{game_id}"), recs, has_next))
                });
            }
        }

        if total > 0 {
            self.emit_activity(format!("hardfought: 0/{total} browse pages…"));
        }

        let mut recordings = Vec::new();
        let mut any_next = false;
        let mut errors = Vec::new();
        let mut done = 0usize;

        while let Some(res) = futs.next().await {
            done += 1;
            self.emit_page_done();
            match res {
                Ok((label, recs, has_next)) => {
                    let n = recs.len();
                    recordings.extend(recs);
                    if has_next {
                        any_next = true;
                    }
                    self.emit_activity(format!(
                        "hardfought: {label} +{n} ({done}/{total})"
                    ));
                }
                Err(e) => {
                    errors.push(format!("{e:#}"));
                    self.emit_activity(format!("hardfought: error ({done}/{total})"));
                }
            }
        }

        if recordings.is_empty() && !errors.is_empty() && page == 1 {
            anyhow::bail!("Hardfought archive: {}", errors.join("; "));
        }

        Ok(ArchivePage {
            recordings,
            next_page: if any_next { Some(page + 1) } else { None },
            warning: None,
        })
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

fn parse_browse_page(
    player: &str,
    game_id: &str,
    region: &str,
    html: &str,
) -> Result<(Vec<Recording>, bool)> {
    let doc = Html::parse_document(html);
    let sel = Selector::parse("a").unwrap();
    let mut out = Vec::new();

    for a in doc.select(&sel) {
        let href = match a.value().attr("href") {
            Some(h) => h,
            None => continue,
        };
        let text = a.text().collect::<String>().trim().to_string();

        let is_dl = text == "dl"
            || href.contains(".ttyrec")
            || href.contains("s3.amazonaws.com/ttyrec");
        if !is_dl {
            continue;
        }

        let abs = if href.starts_with("http") {
            href.to_string()
        } else {
            continue;
        };
        if !abs.contains("ttyrec") {
            continue;
        }

        let name = abs
            .rsplit('/')
            .next()
            .unwrap_or("recording.ttyrec.gz")
            .to_string();
        if !is_ttyrec_name(&name) && !abs.contains(".ttyrec") {
            continue;
        }

        let started_at = parse_ttyrec_timestamp(&name).unwrap_or_else(chrono::Utc::now);
        out.push(Recording {
            server: "hardfought".into(),
            region: Some(region.to_string()),
            game: game_id.to_string(),
            player: player.to_string(),
            started_at,
            size_bytes: None,
            download_url: abs.clone(),
            cache_key: format!("hdf|{abs}"),
            source: RecordingSource::Archive,
        });
    }

    let mut seen = std::collections::HashSet::new();
    out.retain(|r| seen.insert(r.download_url.clone()));

    let has_next = html.contains("Next &raquo;")
        || html.contains("Next »")
        || doc.select(&sel).any(|a| {
            let t = a.text().collect::<String>();
            t.contains("Next")
                && a.value()
                    .attr("href")
                    .map(|h| h.contains("s3page="))
                    .unwrap_or(false)
        });

    Ok((out, has_next))
}
