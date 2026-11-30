use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

pub const APP_NAME: &str = "ttyreview";

/// Default Hardfought games (display names used in config).
pub const DEFAULT_HDF_GAMES: &[&str] = &[
    "NetHack 36x/37x-hdf",
    "NetHack 343-hdf",
    "TNNT",
    "NetHackathon",
];

pub const DEFAULT_HDF_REGIONS: &[&str] = &["us"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Viewer {
    pub name: String,
    pub cmd: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// NetHack accounts used when CLI omits PLAYER names.
    pub default_players: Vec<String>,
    /// Fetch NAO userdata “recent” ttyrec directory indexes.
    pub nao_recent_enabled: bool,
    /// Fetch NAO archive browse (may open Chromium for Cloudflare).
    pub nao_archive_enabled: bool,
    pub hdf_enabled: bool,
    pub hdf_games: Vec<String>,
    pub hdf_regions: Vec<String>,
    /// Named ttyrec viewers (ipbt/ttyplay/…). Each cmd must include `{file}`.
    pub viewers: Vec<Viewer>,
    /// Name of the default entry in `viewers`.
    pub default_viewer: String,
    pub cache_dir: PathBuf,
    pub page_size: usize,
}

impl Default for Config {
    fn default() -> Self {
        let (viewers, default_viewer) = default_viewers();
        Self {
            default_players: Vec::new(),
            nao_recent_enabled: true,
            nao_archive_enabled: false,
            hdf_enabled: true,
            hdf_games: DEFAULT_HDF_GAMES.iter().map(|s| (*s).to_string()).collect(),
            hdf_regions: DEFAULT_HDF_REGIONS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            viewers,
            default_viewer,
            cache_dir: default_cache_dir(),
            page_size: 30,
        }
    }
}

impl Config {
    pub fn nao_any_enabled(&self) -> bool {
        self.nao_recent_enabled || self.nao_archive_enabled
    }

    pub fn viewer_index(&self, name: &str) -> Option<usize> {
        self.viewers.iter().position(|v| v.name == name)
    }
}

#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    default_players: Option<Vec<String>>,
    /// Legacy singular form of `default_players`.
    default_player: Option<String>,
    /// Legacy: when set, applies to both recent and archive unless those keys are present.
    nao_enabled: Option<bool>,
    nao_recent_enabled: Option<bool>,
    nao_archive_enabled: Option<bool>,
    hdf_enabled: Option<bool>,
    hdf_games: Option<Vec<String>>,
    hdf_regions: Option<Vec<String>>,
    viewers: Option<Vec<Viewer>>,
    default_viewer: Option<String>,
    /// Legacy single viewer argv.
    viewer_cmd: Option<Vec<String>>,
    /// Legacy alias for `viewer_cmd`.
    player_cmd: Option<Vec<String>>,
    cache_dir: Option<PathBuf>,
    page_size: Option<usize>,
}

fn default_cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_NAME)
}

fn command_on_path(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
        || which_windows(name)
}

#[cfg(windows)]
fn which_windows(name: &str) -> bool {
    Command::new("where")
        .arg(name)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(not(windows))]
fn which_windows(_name: &str) -> bool {
    false
}

fn ipbt_cmd() -> Vec<String> {
    vec![
        "ipbt".into(),
        "--utf8-linedraw".into(),
        "-u".into(),
        "-T".into(),
        "{file}".into(),
    ]
}

fn ttyplay_cmd() -> Vec<String> {
    vec!["ttyplay".into(), "{file}".into()]
}

pub fn default_viewers() -> (Vec<Viewer>, String) {
    let mut viewers = Vec::new();
    if command_on_path("ipbt") {
        viewers.push(Viewer {
            name: "ipbt".into(),
            cmd: ipbt_cmd(),
        });
    }
    if command_on_path("ttyplay") {
        viewers.push(Viewer {
            name: "ttyplay".into(),
            cmd: ttyplay_cmd(),
        });
    }
    if viewers.is_empty() {
        viewers.push(Viewer {
            name: "ipbt".into(),
            cmd: ipbt_cmd(),
        });
    }
    let default_viewer = viewers[0].name.clone();
    (viewers, default_viewer)
}

fn viewer_name_from_cmd(cmd: &[String]) -> String {
    cmd.first()
        .map(|s| {
            Path::new(s)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(s)
                .to_string()
        })
        .unwrap_or_else(|| "viewer".into())
}

pub fn config_path() -> Result<PathBuf> {
    let base = dirs::config_dir().context("could not determine config directory")?;
    Ok(base.join(APP_NAME).join("config.toml"))
}

pub fn load_config() -> Result<Config> {
    let mut cfg = Config::default();
    let path = config_path()?;
    if path.exists() {
        let text = fs::read_to_string(&path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let file: ConfigFile = toml::from_str(&text)
            .with_context(|| format!("parsing config {}", path.display()))?;
        if let Some(v) = file.default_players {
            cfg.default_players = v
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        } else if let Some(v) = file.default_player {
            let v = v.trim().to_string();
            cfg.default_players = if v.is_empty() { Vec::new() } else { vec![v] };
        }
        if let Some(v) = file.nao_enabled {
            cfg.nao_recent_enabled = v;
            cfg.nao_archive_enabled = v;
        }
        if let Some(v) = file.nao_recent_enabled {
            cfg.nao_recent_enabled = v;
        }
        if let Some(v) = file.nao_archive_enabled {
            cfg.nao_archive_enabled = v;
        }
        if let Some(v) = file.hdf_enabled {
            cfg.hdf_enabled = v;
        }
        if let Some(v) = file.hdf_games {
            cfg.hdf_games = v;
        }
        if let Some(v) = file.hdf_regions {
            cfg.hdf_regions = v;
        }
        if let Some(v) = file.cache_dir {
            cfg.cache_dir = v;
        }
        if let Some(v) = file.page_size {
            cfg.page_size = v;
        }

        if let Some(viewers) = file.viewers {
            if viewers.is_empty() {
                bail!("viewers must not be empty");
            }
            cfg.viewers = viewers;
            cfg.default_viewer = file
                .default_viewer
                .unwrap_or_else(|| cfg.viewers[0].name.clone());
        } else if let Some(cmd) = file.viewer_cmd.or(file.player_cmd) {
            let name = viewer_name_from_cmd(&cmd);
            cfg.default_viewer = file.default_viewer.unwrap_or_else(|| name.clone());
            cfg.viewers = vec![Viewer { name, cmd }];
        } else if let Some(name) = file.default_viewer {
            cfg.default_viewer = name;
        }
    }

    validate_viewers(&cfg)?;
    Ok(cfg)
}

pub fn validate_viewer_cmd(cmd: &[String]) -> Result<()> {
    if cmd.is_empty() {
        bail!("viewer cmd must not be empty");
    }
    if !cmd.iter().any(|a| a.contains("{file}")) {
        bail!("viewer cmd must include a {{file}} placeholder");
    }
    Ok(())
}

fn validate_viewers(cfg: &Config) -> Result<()> {
    if cfg.viewers.is_empty() {
        bail!("at least one viewer is required");
    }
    for v in &cfg.viewers {
        if v.name.is_empty() {
            bail!("viewer name must not be empty");
        }
        validate_viewer_cmd(&v.cmd)
            .with_context(|| format!("viewer `{}`", v.name))?;
    }
    if cfg.viewer_index(&cfg.default_viewer).is_none() {
        bail!(
            "default_viewer `{}` not found in viewers",
            cfg.default_viewer
        );
    }
    Ok(())
}

/// Commented starter TOML matching current defaults.
pub fn commented_config_toml(cfg: &Config) -> String {
    let games = toml_string_array(&cfg.hdf_games);
    let regions = toml_string_array(&cfg.hdf_regions);
    let cache = cfg.cache_dir.display();
    let default_players = toml_string_array(&cfg.default_players);
    let viewers_toml = cfg
        .viewers
        .iter()
        .map(|v| {
            format!(
                "  {{ name = \"{}\", cmd = {} }}",
                v.name.replace('"', "\\\""),
                toml_string_array(&v.cmd)
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");

    format!(
        r#"# ttyreview configuration
# Generated by `ttyreview init` / `ttyreview config edit`
# Docs: https://github.com/TheLocehiliosan/ttyreview
#
# Terminology:
#   NetHack *player*  = account name you search for (CLI PLAYERs or default_players)
#   *viewer*          = external ttyrec tool (ipbt, ttyplay, …)

# Used when CLI omits PLAYER names (empty to require CLI)
default_players = {default_players}

# Search nethack.alt.org (NAO) recent userdata ttyrecs
nao_recent_enabled = {nao_recent}

# Search NAO archive browse (may open Chromium for Cloudflare)
nao_archive_enabled = {nao_archive}

# Search Hardfought (all configured regions × games)
hdf_enabled = {hdf}

# Hardfought game modes to search
hdf_games = {games}

# Hardfought regions (us / eu / au)
hdf_regions = {regions}

# Named ttyrec viewers. Each cmd must include {{file}}.
viewers = [
{viewers_toml}
]
default_viewer = "{default_viewer}"

# Where downloaded ttyrecs are stored (normalized as .ttyrec.gz)
cache_dir = "{cache}"

# Initial merged list page size (load-more fetches more)
page_size = {page}
"#,
        default_players = default_players,
        nao_recent = cfg.nao_recent_enabled,
        nao_archive = cfg.nao_archive_enabled,
        hdf = cfg.hdf_enabled,
        games = games,
        regions = regions,
        default_viewer = cfg.default_viewer,
        cache = cache,
        page = cfg.page_size,
    )
}

fn toml_string_array(items: &[String]) -> String {
    let inner = items
        .iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

pub fn write_config_file(path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "config already exists at {} (use --force to overwrite)",
            path.display()
        );
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let cfg = Config::default();
    fs::write(path, commented_config_toml(&cfg))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

pub fn open_in_editor(path: &Path) -> Result<()> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| {
            if cfg!(windows) {
                "notepad".into()
            } else {
                "vi".into()
            }
        });
    let status = Command::new(&editor)
        .arg(path)
        .status()
        .with_context(|| format!("launching editor `{editor}`"))?;
    if !status.success() {
        bail!("editor `{editor}` exited with {status}");
    }
    Ok(())
}

pub fn effective_config_toml(cfg: &Config) -> String {
    #[derive(Serialize)]
    struct Dump<'a> {
        default_players: &'a [String],
        nao_recent_enabled: bool,
        nao_archive_enabled: bool,
        hdf_enabled: bool,
        hdf_games: &'a [String],
        hdf_regions: &'a [String],
        viewers: &'a [Viewer],
        default_viewer: &'a str,
        cache_dir: String,
        page_size: usize,
    }
    let dump = Dump {
        default_players: &cfg.default_players,
        nao_recent_enabled: cfg.nao_recent_enabled,
        nao_archive_enabled: cfg.nao_archive_enabled,
        hdf_enabled: cfg.hdf_enabled,
        hdf_games: &cfg.hdf_games,
        hdf_regions: &cfg.hdf_regions,
        viewers: &cfg.viewers,
        default_viewer: &cfg.default_viewer,
        cache_dir: cfg.cache_dir.display().to_string(),
        page_size: cfg.page_size,
    };
    toml::to_string_pretty(&dump).unwrap_or_else(|_| String::from("# serialize error\n"))
}

