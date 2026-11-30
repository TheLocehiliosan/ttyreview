use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use futures::stream::{FuturesUnordered, StreamExt};
use reqwest::Client;
use scraper::{Html, Selector};

use crate::adapters::{hdf_browse_slug, ArchivePage, ServerAdapter};
use crate::httputil::{fetch_text, is_ttyrec_name, parse_ttyrec_timestamp};
use crate::recording::{Recording, RecordingSource};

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

    fn browse_url(browse_slug: &str, region: &str, player: &str, page: u32) -> String {
        let mut url = format!(
            "https://www.hardfought.org/nh/{browse_slug}/browsettyrec-{region}.php?player={}",
            urlencoding_encode(player)
        );
        if page > 1 {
            url.push_str(&format!("&s3page={page}"));
        }
        url
    }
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

        for game_display in &self.games {
            let Some(browse_slug) = hdf_browse_slug(game_display) else {
                continue;
            };
            for region in &self.regions {
                let client = client.clone();
                let url = Self::browse_url(browse_slug, region, player, page);
                let region = region.clone();
                let game_display = game_display.clone();
                let player = player.to_string();
                total += 1;
                futs.push(async move {
                    let html = fetch_text(&client, &url).await?;
                    let (recs, has_next) =
                        parse_browse_page(&player, &game_display, &region, &html)?;
                    Ok::<_, anyhow::Error>((format!("{region}/{game_display}"), recs, has_next))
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
    game_display: &str,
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
            game: game_display.to_string(),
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
