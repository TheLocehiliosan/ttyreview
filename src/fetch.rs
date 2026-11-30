use std::sync::Arc;

use anyhow::Result;
use reqwest::Client;
use tokio::sync::mpsc;

use crate::adapters::hardfought::{HardfoughtAdapter, HdfProgress};
use crate::adapters::nao::NaoAdapter;
use crate::adapters::{hdf_browse_slug, ArchivePage, ServerAdapter};
use crate::cache::Cache;
use crate::config::Config;
use crate::recording::Recording;

/// Channel payload: fetch generation + event (stale generations are ignored by the TUI).
pub type FetchSender = mpsc::UnboundedSender<(u64, FetchEvent)>;

#[derive(Clone)]
struct FetchTx {
    epoch: u64,
    tx: FetchSender,
}

impl FetchTx {
    fn send(&self, event: FetchEvent) {
        let _ = self.tx.send((self.epoch, event));
    }
}

fn hdf_progress_callback(tx: FetchTx) -> impl Fn(HdfProgress) + Send + Sync {
    move |msg| {
        let ev = match msg {
            HdfProgress::Activity(s) => FetchEvent::Activity(s),
            HdfProgress::PageDone => FetchEvent::UnitDone,
        };
        tx.send(ev);
    }
}

#[derive(Debug)]
pub enum FetchEvent {
    /// Top-level task began (e.g. nao/archive).
    TaskStart,
    /// Live detail while work is in flight.
    Activity(String),
    /// One atomic work unit finished (NAO source query, or one HDF browse page).
    UnitDone,
    TaskDone,
    SourceError { source: String, message: String },
    Recordings(Vec<Recording>),
    ArchivePage {
        source: String,
        player: String,
        page: ArchivePage,
    },
    Done,
}

/// Expected work units for one player.
fn units_per_player(cfg: &Config) -> usize {
    let mut n = 0usize;
    if cfg.nao_recent_enabled {
        n += 1;
    }
    if cfg.nao_archive_enabled {
        n += 1;
    }
    if cfg.hdf_enabled {
        let games = cfg
            .hdf_games
            .iter()
            .filter(|g| hdf_browse_slug(g).is_some())
            .count();
        n += games.saturating_mul(cfg.hdf_regions.len());
    }
    n
}

/// Expected work units for the header progress counter.
pub fn expected_fetch_units(cfg: &Config, player_count: usize) -> usize {
    units_per_player(cfg).saturating_mul(player_count)
}

/// Work units for loading the next archive page for one source.
pub fn expected_load_more_units(cfg: &Config, source: &str) -> usize {
    if source == "nao" {
        1
    } else if cfg.hdf_enabled {
        cfg.hdf_games
            .iter()
            .filter(|g| hdf_browse_slug(g).is_some())
            .count()
            .saturating_mul(cfg.hdf_regions.len())
            .max(1)
    } else {
        1
    }
}

pub fn spawn_initial_fetch(
    client: Client,
    cfg: Arc<Config>,
    players: Vec<String>,
    epoch: u64,
    tx: FetchSender,
) {
    let tx = FetchTx { epoch, tx };
    tokio::spawn(async move {
        tx.send(FetchEvent::Activity("starting search…".into()));
        let list_cache = Cache::new(cfg.cache_dir.clone())
            .ok()
            .map(|c| c.archive_lists());

        let multi = players.len() > 1;
        let mut handles = Vec::new();

        for player in players {
            let mut adapters: Vec<(Arc<dyn ServerAdapter>, bool, bool)> = Vec::new();
            if cfg.nao_any_enabled() {
                adapters.push((
                    Arc::new(NaoAdapter::new(
                        cfg.nao_recent_enabled,
                        cfg.nao_archive_enabled,
                    )),
                    cfg.nao_recent_enabled,
                    cfg.nao_archive_enabled,
                ));
            }
            if cfg.hdf_enabled {
                adapters.push((
                    Arc::new(
                        HardfoughtAdapter::new(cfg.hdf_games.clone(), cfg.hdf_regions.clone())
                            .with_progress(hdf_progress_callback(tx.clone())),
                    ),
                    false,
                    true,
                ));
            }

            for (adapter, do_recent, do_archive) in adapters {
                let client = client.clone();
                let player = player.clone();
                let tx = tx.clone();
                let list_cache = list_cache.clone();
                let name = adapter.name().to_string();
                let label = if multi {
                    format!("{player}/{name}")
                } else {
                    name.clone()
                };

                if do_recent {
                    let client = client.clone();
                    let player = player.clone();
                    let tx = tx.clone();
                    let adapter = adapter.clone();
                    let label = label.clone();
                    let id = format!("{label}/recent");
                    handles.push(tokio::spawn(async move {
                        tx.send(FetchEvent::TaskStart);
                        tx.send(FetchEvent::Activity(format!("{label}: recent…")));
                        match adapter.list_recent(&client, &player).await {
                            Ok(recs) => {
                                tx.send(FetchEvent::Activity(format!(
                                    "{label}: {} recent",
                                    recs.len()
                                )));
                                tx.send(FetchEvent::Recordings(recs));
                            }
                            Err(e) => {
                                tx.send(FetchEvent::SourceError {
                                    source: id.clone(),
                                    message: format!("{e:#}"),
                                });
                            }
                        }
                        tx.send(FetchEvent::UnitDone);
                        tx.send(FetchEvent::TaskDone);
                    }));
                }

                if do_archive {
                    let client = client.clone();
                    let player = player.clone();
                    let tx = tx.clone();
                    let adapter = adapter.clone();
                    let name = name.clone();
                    let label = label.clone();
                    let list_cache = list_cache.clone();
                    let id = format!("{label}/archive");
                    handles.push(tokio::spawn(async move {
                        tx.send(FetchEvent::TaskStart);
                        let archive_status = if name == "nao" {
                            format!("{label}: archive (browser may open for Cloudflare)…")
                        } else {
                            format!("{label}: querying www browse pages…")
                        };
                        tx.send(FetchEvent::Activity(archive_status));
                        let result = if name == "nao" {
                            list_archive_cached(
                                list_cache.as_ref(),
                                adapter.as_ref(),
                                &client,
                                &player,
                                1,
                            )
                            .await
                        } else {
                            adapter
                                .list_archive(&client, &player, 1)
                                .await
                                .map(|page| (page, false))
                        };
                        let is_nao = name == "nao";
                        match result {
                            Ok((page, from_cache)) => {
                                if let Some(ref w) = page.warning {
                                    tx.send(FetchEvent::SourceError {
                                        source: id.clone(),
                                        message: w.clone(),
                                    });
                                }
                                let cached = if from_cache { " (cached)" } else { "" };
                                tx.send(FetchEvent::Activity(format!(
                                    "{label}: {} archive (page 1){cached}",
                                    page.recordings.len()
                                )));
                                tx.send(FetchEvent::ArchivePage {
                                    source: name,
                                    player,
                                    page,
                                });
                            }
                            Err(e) => {
                                tx.send(FetchEvent::SourceError {
                                    source: id.clone(),
                                    message: format!("{e:#}"),
                                });
                            }
                        }
                        if is_nao {
                            tx.send(FetchEvent::UnitDone);
                        }
                        tx.send(FetchEvent::TaskDone);
                    }));
                }
            }
        }

        for h in handles {
            let _ = h.await;
        }
        tx.send(FetchEvent::Done);
    });
}

pub fn spawn_load_more_archive(
    client: Client,
    cfg: Arc<Config>,
    player: String,
    source: String,
    page: u32,
    epoch: u64,
    tx: FetchSender,
) {
    let tx = FetchTx { epoch, tx };
    tokio::spawn(async move {
        let label = format!("{player}/{source}");
        tx.send(FetchEvent::TaskStart);
        tx.send(FetchEvent::Activity(if source == "nao" {
            format!("{label}: archive page {page} (browser may open for Cloudflare)…")
        } else {
            format!("{label}: archive page {page}…")
        }));
        if source == "nao" && !cfg.nao_archive_enabled {
            tx.send(FetchEvent::SourceError {
                source: format!("{label}/archive"),
                message: "nao_archive_enabled is false".into(),
            });
            tx.send(FetchEvent::UnitDone);
            tx.send(FetchEvent::TaskDone);
            return;
        }
        let adapter: Box<dyn ServerAdapter> = if source == "nao" {
            Box::new(NaoAdapter::new(
                cfg.nao_recent_enabled,
                cfg.nao_archive_enabled,
            ))
        } else {
            Box::new(
                HardfoughtAdapter::new(cfg.hdf_games.clone(), cfg.hdf_regions.clone())
                    .with_progress(hdf_progress_callback(tx.clone())),
            )
        };
        let result = if source == "nao" {
            let list_cache = Cache::new(cfg.cache_dir.clone())
                .ok()
                .map(|c| c.archive_lists());
            list_archive_cached(
                list_cache.as_ref(),
                adapter.as_ref(),
                &client,
                &player,
                page,
            )
            .await
        } else {
            adapter
                .list_archive(&client, &player, page)
                .await
                .map(|page_data| (page_data, false))
        };
        let is_nao = source == "nao";
        match result {
            Ok((page_data, from_cache)) => {
                if let Some(ref w) = page_data.warning {
                    tx.send(FetchEvent::SourceError {
                        source: format!("{label}/archive"),
                        message: w.clone(),
                    });
                }
                if from_cache {
                    tx.send(FetchEvent::Activity(format!(
                        "{label}: archive page {page} (cached)"
                    )));
                } else {
                    tx.send(FetchEvent::Activity(format!(
                        "{label}: {} on page {page}",
                        page_data.recordings.len()
                    )));
                }
                tx.send(FetchEvent::ArchivePage {
                    source,
                    player,
                    page: page_data,
                });
            }
            Err(e) => {
                tx.send(FetchEvent::SourceError {
                    source: format!("{label}/archive"),
                    message: format!("{e:#}"),
                });
            }
        }
        if is_nao {
            tx.send(FetchEvent::UnitDone);
        }
        tx.send(FetchEvent::TaskDone);
    });
}

/// Fetch a NAO archive page, preferring a fresh non-empty disk cache entry.
pub async fn list_archive_cached(
    cache: Option<&crate::cache::ArchiveListCache>,
    adapter: &dyn ServerAdapter,
    client: &Client,
    player: &str,
    page: u32,
) -> Result<(ArchivePage, bool)> {
    if let Some(cache) = cache {
        if let Ok(Some(cached)) = cache.get(player, page) {
            return Ok((cached, true));
        }
    }
    let page_data = adapter.list_archive(client, player, page).await?;
    if let Some(cache) = cache {
        let _ = cache.put(player, page, &page_data);
    }
    Ok((page_data, false))
}

pub async fn download_recording(client: &Client, url: &str) -> Result<Vec<u8>> {
    crate::httputil::fetch_bytes(client, url).await
}
