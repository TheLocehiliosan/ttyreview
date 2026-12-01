mod adapters;
mod cache;
mod config;
mod fetch;
mod httputil;
mod nao_browse;
mod play;
mod recording;
mod ui;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use crate::adapters::hardfought::list_hdf_games;
use crate::config::{
    config_path, effective_config_toml, load_config, open_in_editor, write_config_file,
    DEFAULT_HDF_GAMES,
};
use crate::httputil::http_client;

#[derive(Parser, Debug)]
#[command(
    name = "ttyreview",
    version,
    about = "Review NetHack ttyrec recordings from public servers",
    long_about = "Search public servers for NetHack player ttyrecs, pick one in a TUI, and \
play it with an external ttyrec viewer (ipbt/ttyplay)."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// NetHack player / account name(s) to search (case-sensitive on most servers).
    /// Optional when config sets default_players; TUI can also edit players with `p`.
    #[arg(value_name = "PLAYER")]
    players: Vec<String>,

    /// Use built-in fixture recordings instead of network fetch (UI development)
    #[arg(long, hide = true)]
    fixtures: bool,

    /// Fetch and print recordings to stdout (no TUI; useful for debugging network search)
    #[arg(long, hide = true)]
    list: bool,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Write a commented starter config.toml
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Config helpers
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Cache helpers
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
    /// Hardfought helpers
    Hdf {
        #[command(subcommand)]
        action: HdfAction,
    },
}

#[derive(Subcommand, Debug)]
enum ConfigAction {
    /// Print the config file path
    Path,
    /// Print effective config (defaults ∪ file)
    Show,
    /// Create config if missing, then open in $EDITOR
    Edit,
}

#[derive(Subcommand, Debug)]
enum CacheAction {
    /// Print the cache directory path
    Path,
    /// Delete cached ttyrecs and/or NAO archive lists
    Clear {
        /// Only remove NAO archive list cache (keep downloaded ttyrecs)
        #[arg(long)]
        lists_only: bool,
    },
}

#[derive(Subcommand, Debug)]
enum HdfAction {
    /// List Hardfought game ids from the public ttyrecs index
    Games,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Some(Commands::Init { force }) => {
            let path = config_path()?;
            write_config_file(&path, force)?;
            println!("Wrote {}", path.display());
            return Ok(());
        }
        Some(Commands::Config { action }) => match action {
            ConfigAction::Path => {
                println!("{}", config_path()?.display());
                return Ok(());
            }
            ConfigAction::Show => {
                let cfg = load_config()?;
                print!("{}", effective_config_toml(&cfg));
                return Ok(());
            }
            ConfigAction::Edit => {
                let path = config_path()?;
                if !path.exists() {
                    write_config_file(&path, false)?;
                    println!("Created {}", path.display());
                }
                open_in_editor(&path)?;
                return Ok(());
            }
        },
        Some(Commands::Cache { action }) => {
            let cfg = load_config()?;
            let cache = crate::cache::Cache::new(cfg.cache_dir.clone())?;
            match action {
                CacheAction::Path => {
                    println!("{}", cache.root().display());
                }
                CacheAction::Clear { lists_only } => {
                    if lists_only {
                        cache.clear_archive_lists()?;
                        println!(
                            "Cleared NAO archive lists under {}/archive-lists",
                            cache.root().display()
                        );
                    } else {
                        let root = cache.root().display().to_string();
                        cache.clear_all()?;
                        println!("Cleared cache at {root}");
                    }
                }
            }
            return Ok(());
        }
        Some(Commands::Hdf { action }) => match action {
            HdfAction::Games => {
                let client = http_client()?;
                let games = list_hdf_games(&client).await?;
                if games.is_empty() {
                    bail!("No Hardfought games found on {}", "https://www.hardfought.org/nethack/ttyrecs/");
                }
                let id_width = games
                    .iter()
                    .map(|g| g.id.len())
                    .max()
                    .unwrap_or(2)
                    .max(2);
                println!("{:<id_width$}  name", "id");
                for g in &games {
                    println!("{:<id_width$}  {}", g.id, g.name);
                }
                let sample = DEFAULT_HDF_GAMES
                    .iter()
                    .map(|s| format!("\"{s}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                println!();
                println!("# Example config (defaults):");
                println!("# hdf_games = [{sample}]");
                return Ok(());
            }
        },
        None => {}
    }

    let cfg = load_config()?;

    let players = if !cli.players.is_empty() {
        cli.players
    } else {
        cfg.default_players.clone()
    };

    let client = http_client()?;

    if cli.list {
        if players.is_empty() {
            bail!("NetHack player name required for --list (CLI PLAYER or config default_players)");
        }
        for player in &players {
            println!("=== {player} ===");
            list_recordings(&client, &cfg, player).await?;
        }
        return Ok(());
    }

    // The TUI is a blocking event loop; without block_in_place, Tokio worker
    // threads can starve and background fetches never complete (empty list).
    tokio::task::block_in_place(|| ui::run_tui(players, cfg, client, cli.fixtures))?;
    Ok(())
}

async fn list_recordings(
    client: &reqwest::Client,
    cfg: &crate::config::Config,
    player: &str,
) -> Result<()> {
    use crate::adapters::hardfought::HardfoughtAdapter;
    use crate::adapters::nao::NaoAdapter;
    use crate::adapters::ServerAdapter;

    let mut total = 0usize;

    let list_cache = crate::cache::Cache::new(cfg.cache_dir.clone())
        .ok()
        .map(|c| c.archive_lists());

    if cfg.nao_any_enabled() {
        let nao = NaoAdapter::new(cfg.nao_recent_enabled, cfg.nao_archive_enabled);
        if cfg.nao_recent_enabled {
            match nao.list_recent(client, player).await {
                Ok(recs) => {
                    println!("nao/recent: {} recording(s)", recs.len());
                    for r in &recs {
                        println!(
                            "  {}  {}  {}",
                            r.started_at.format("%Y-%m-%d %H:%M:%S"),
                            r.display_server(),
                            r.download_url
                        );
                    }
                    total += recs.len();
                }
                Err(e) => println!("nao/recent ERROR: {e:#}"),
            }
        }
        if cfg.nao_archive_enabled {
            match crate::fetch::list_archive_cached(
                list_cache.as_ref(),
                &nao,
                client,
                player,
                1,
            )
            .await
            {
                Ok((page, from_cache)) => {
                    if let Some(ref w) = page.warning {
                        println!("nao/archive WARN: {w}");
                    }
                    println!(
                        "nao/archive p1: {} recording(s), next={:?}{}",
                        page.recordings.len(),
                        page.next_page,
                        if from_cache { " (cached)" } else { "" }
                    );
                    for r in page.recordings.iter().take(5) {
                        println!(
                            "  {}  {}",
                            r.started_at.format("%Y-%m-%d %H:%M:%S"),
                            r.download_url
                        );
                    }
                    if page.recordings.len() > 5 {
                        println!("  …");
                    }
                    total += page.recordings.len();
                }
                Err(e) => println!("nao/archive ERROR: {e:#}"),
            }
        }
    }

    if cfg.hdf_enabled {
        let hdf = HardfoughtAdapter::new(cfg.hdf_games.clone(), cfg.hdf_regions.clone());
        match hdf.list_archive(client, player, 1).await {
            Ok(page) => {
                println!(
                    "hardfought/archive p1: {} recording(s), next={:?}",
                    page.recordings.len(),
                    page.next_page
                );
                for r in page.recordings.iter().take(10) {
                    println!(
                        "  {}  {}  {}  {}",
                        r.started_at.format("%Y-%m-%d %H:%M:%S"),
                        r.display_server(),
                        r.game,
                        r.download_url
                    );
                }
                if page.recordings.len() > 10 {
                    println!("  … ({} more)", page.recordings.len() - 10);
                }
                total += page.recordings.len();
            }
            Err(e) => println!("hardfought/archive ERROR: {e:#}"),
        }
    }

    println!("total listed: {total}");
    Ok(())
}
