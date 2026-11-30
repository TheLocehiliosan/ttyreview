use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use flate2::read::{GzDecoder, MultiGzDecoder};
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::adapters::ArchivePage;
use crate::recording::Recording;

/// How long a successful non-empty NAO archive list stays valid without re-fetching.
pub const DEFAULT_ARCHIVE_LIST_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Persistent cache: store uniform gzip ttyrecs keyed by recording identity.
pub struct Cache {
    root: PathBuf,
}

impl Cache {
    pub fn new(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root)
            .with_context(|| format!("creating cache dir {}", root.display()))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn archive_lists(&self) -> ArchiveListCache {
        ArchiveListCache {
            root: self.root.join("archive-lists"),
            ttl: DEFAULT_ARCHIVE_LIST_TTL,
        }
    }

    /// Remove NAO archive list cache entries only.
    pub fn clear_archive_lists(&self) -> Result<()> {
        let dir = self.root.join("archive-lists");
        if dir.is_dir() {
            fs::remove_dir_all(&dir)
                .with_context(|| format!("removing {}", dir.display()))?;
        }
        Ok(())
    }

    /// Remove the entire cache directory (ttyrecs, archive lists, temp files).
    pub fn clear_all(&self) -> Result<()> {
        if self.root.is_dir() {
            fs::remove_dir_all(&self.root)
                .with_context(|| format!("removing {}", self.root.display()))?;
        }
        fs::create_dir_all(&self.root)
            .with_context(|| format!("recreating {}", self.root.display()))?;
        Ok(())
    }

    pub fn gzip_path(&self, rec: &Recording) -> PathBuf {
        let digest = {
            let mut h = Sha256::new();
            h.update(rec.cache_key.as_bytes());
            hex::encode(h.finalize())
        };
        self.root.join(format!("{digest}.ttyrec.gz"))
    }

    pub fn has(&self, rec: &Recording) -> bool {
        self.gzip_path(rec).is_file()
    }

    /// Store raw or compressed download bytes as uniform `.ttyrec.gz`.
    pub fn store_download(&self, rec: &Recording, bytes: &[u8], hint_name: &str) -> Result<PathBuf> {
        let raw = decompress_to_raw(bytes, hint_name)?;
        let path = self.gzip_path(rec);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = File::create(&path).with_context(|| format!("create {}", path.display()))?;
        let mut enc = GzEncoder::new(file, Compression::default());
        enc.write_all(&raw)
            .with_context(|| format!("compress {}", path.display()))?;
        enc.finish()?;
        Ok(path)
    }

    /// Materialize a temporary uncompressed `.ttyrec` for external players.
    pub fn materialize_raw(&self, rec: &Recording) -> Result<PathBuf> {
        let gz = self.gzip_path(rec);
        if !gz.is_file() {
            bail!("not in cache: {}", rec.cache_key);
        }
        let tmp_dir = self.root.join("tmp");
        fs::create_dir_all(&tmp_dir)?;
        let digest = gz.file_stem().and_then(|s| s.to_str()).unwrap_or("play");
        let raw_path = tmp_dir.join(format!("{digest}.ttyrec"));
        let file = File::open(&gz).with_context(|| format!("open {}", gz.display()))?;
        let mut dec = MultiGzDecoder::new(file);
        let mut raw = Vec::new();
        dec.read_to_end(&mut raw)
            .with_context(|| format!("gunzip {}", gz.display()))?;
        fs::write(&raw_path, &raw).with_context(|| format!("write {}", raw_path.display()))?;
        Ok(raw_path)
    }
}

pub fn decompress_to_raw(bytes: &[u8], hint_name: &str) -> Result<Vec<u8>> {
    let lower = hint_name.to_ascii_lowercase();
    if lower.ends_with(".ttyrec") && !lower.ends_with(".gz") && !lower.contains(".ttyrec.") {
        return Ok(bytes.to_vec());
    }
    if lower.ends_with(".gz") || lower.ends_with(".ttyrec.gz") || looks_like_gzip(bytes) {
        let mut dec = GzDecoder::new(bytes);
        let mut out = Vec::new();
        match dec.read_to_end(&mut out) {
            Ok(_) => return Ok(out),
            Err(_) => {
                // fall through to try other formats / raw
            }
        }
    }
    if lower.ends_with(".bz2") || lower.ends_with(".ttyrec.bz2") {
        let mut dec = bzip2::read::BzDecoder::new(bytes);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).context("bzip2 decompress")?;
        return Ok(out);
    }
    if lower.ends_with(".xz") || lower.ends_with(".ttyrec.xz") {
        let mut dec = xz2::read::XzDecoder::new(bytes);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).context("xz decompress")?;
        return Ok(out);
    }
    // Already raw or unknown: treat as raw ttyrec.
    Ok(bytes.to_vec())
}

fn looks_like_gzip(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b
}

pub fn filename_from_url(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.next_back().map(|x| x.to_string()))
        })
        .unwrap_or_else(|| "recording.ttyrec.gz".into())
}

/// Disk cache for successful NAO archive listing pages (avoids re-hitting CF/Chromium).
/// Hardfought is not cached here — its browse results are one flat set and cheap to refetch.
#[derive(Debug, Clone)]
pub struct ArchiveListCache {
    root: PathBuf,
    ttl: Duration,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedArchivePage {
    saved_at: DateTime<Utc>,
    recordings: Vec<Recording>,
    next_page: Option<u32>,
}

impl ArchiveListCache {
    fn path(&self, player: &str, page: u32) -> PathBuf {
        let mut h = Sha256::new();
        h.update(b"nao\0");
        h.update(player.as_bytes());
        h.update(b"\0");
        h.update(page.to_string().as_bytes());
        let digest = hex::encode(h.finalize());
        self.root.join(format!("{digest}.json"))
    }

    /// Return a cached NAO page if present, non-empty, and still within TTL.
    pub fn get(&self, player: &str, page: u32) -> Result<Option<ArchivePage>> {
        if self.ttl.is_zero() {
            return Ok(None);
        }
        let path = self.path(player, page);
        if !path.is_file() {
            return Ok(None);
        }
        let text = fs::read_to_string(&path)
            .with_context(|| format!("reading archive list cache {}", path.display()))?;
        let cached: CachedArchivePage = serde_json::from_str(&text)
            .with_context(|| format!("parsing archive list cache {}", path.display()))?;
        if cached.recordings.is_empty() {
            return Ok(None);
        }
        let age = Utc::now().signed_duration_since(cached.saved_at);
        if age.to_std().unwrap_or(Duration::MAX) > self.ttl {
            return Ok(None);
        }
        Ok(Some(ArchivePage {
            recordings: cached.recordings,
            next_page: cached.next_page,
            warning: None,
        }))
    }

    /// Store a successful non-empty NAO archive page (ignores empty / warned pages).
    pub fn put(&self, player: &str, page: u32, archive: &ArchivePage) -> Result<()> {
        if archive.recordings.is_empty() || archive.warning.is_some() {
            return Ok(());
        }
        fs::create_dir_all(&self.root)
            .with_context(|| format!("creating {}", self.root.display()))?;
        let cached = CachedArchivePage {
            saved_at: Utc::now(),
            recordings: archive.recordings.clone(),
            next_page: archive.next_page,
        };
        let path = self.path(player, page);
        let text = serde_json::to_string_pretty(&cached).context("serialize archive list cache")?;
        atomic_write(&path, text.as_bytes())
            .with_context(|| format!("writing archive list cache {}", path.display()))?;
        Ok(())
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}
