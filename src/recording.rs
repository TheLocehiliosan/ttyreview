use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A discoverable ttyrec on a public server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recording {
    pub server: String,
    pub region: Option<String>,
    pub game: String,
    pub player: String,
    pub started_at: DateTime<Utc>,
    pub size_bytes: Option<u64>,
    pub download_url: String,
    /// Stable cache key (server + path identity).
    pub cache_key: String,
    pub source: RecordingSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordingSource {
    Recent,
    Archive,
}

impl Recording {
    pub fn display_server(&self) -> String {
        match &self.region {
            Some(r) => format!("{}/{}", self.server, r),
            None => self.server.clone(),
        }
    }

    /// Filename from the download URL when it looks like a ttyrec (query stripped).
    pub fn ttyrec_basename(&self) -> Option<&str> {
        let path = self.download_url.split('?').next().unwrap_or(&self.download_url);
        let name = path.rsplit('/').next().unwrap_or(path);
        let lower = name.to_ascii_lowercase();
        if lower.contains(".ttyrec") {
            Some(name)
        } else {
            None
        }
    }

    /// Normalized stem: `2026-11-27.02:40:42.732.ttyrec.gz` → `2026-11-27.02:40:42.732`
    pub fn ttyrec_stem(&self) -> Option<String> {
        let name = self.ttyrec_basename()?;
        let mut stem = name.to_ascii_lowercase();
        for ext in [".gz", ".bz2", ".xz"] {
            if let Some(stripped) = stem.strip_suffix(ext) {
                stem = stripped.to_string();
            }
        }
        if let Some(stripped) = stem.strip_suffix(".ttyrec") {
            stem = stripped.to_string();
        }
        if stem.is_empty() {
            None
        } else {
            Some(stem)
        }
    }

    fn same_place(&self, other: &Recording) -> bool {
        self.server == other.server
            && self.player == other.player
            && self.region == other.region
            && self.game == other.game
    }

    fn place_key(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.server,
            self.player,
            self.region.as_deref().unwrap_or(""),
            self.game
        )
    }

    /// Stem truncated to second precision so `…42.732` and `…42` share a key.
    fn stem_prefix(&self) -> Option<String> {
        let stem = self.ttyrec_stem()?;
        Some(stem.chars().take(19).collect())
    }

    /// Keys used for O(1) dedup; any shared key means `is_same_recording`.
    pub fn dedup_keys(&self) -> Vec<String> {
        let mut keys = vec![
            format!("ck|{}", self.cache_key),
            format!("url|{}", self.download_url),
        ];
        let place = self.place_key();
        if let Some(stem) = self.stem_prefix() {
            keys.push(format!("stem|{place}|{stem}"));
        }
        keys.push(format!("ts|{place}|{}", self.started_at.timestamp()));
        keys
    }

    pub fn is_same_recording(&self, other: &Recording) -> bool {
        if self.cache_key == other.cache_key || self.download_url == other.download_url {
            return true;
        }
        if !self.same_place(other) {
            return false;
        }
        // Same ttyrec file under different hosts/paths (userdata vs browse/S3).
        if let (Some(a), Some(b)) = (self.ttyrec_stem(), other.ttyrec_stem()) {
            if a == b {
                return true;
            }
            // Subsecond precision sometimes omitted on one link.
            if a.starts_with(&b) || b.starts_with(&a) {
                return true;
            }
        }
        // Same start time — recent vs archive often share the display timestamp even when
        // URLs differ enough that stems don't match (e.g. "dl" wrappers).
        self.started_at.timestamp() == other.started_at.timestamp()
    }

    fn url_quality(&self) -> u8 {
        let u = self.download_url.to_ascii_lowercase();
        let mut score = 0u8;
        if self.ttyrec_basename().is_some() {
            score += 2;
        }
        if u.contains("/userdata/") {
            score += 2;
        }
        if u.contains(".ttyrec") {
            score += 1;
        }
        if u.contains("s3.amazonaws") {
            score += 1;
        }
        // Deprioritize web-player wrappers.
        if u.contains("/trd") && !u.contains(".ttyrec") {
            score = score.saturating_sub(3);
        }
        score
    }

    /// Prefer recent userdata / direct .ttyrec links over archive wrappers.
    pub fn prefer_over(&self, other: &Recording) -> bool {
        use RecordingSource::*;
        match (self.source, other.source) {
            (Recent, Archive) => true,
            (Archive, Recent) => false,
            _ => self.url_quality() > other.url_quality(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(source: RecordingSource, url: &str, ts: &str) -> Recording {
        let started_at = chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S")
            .unwrap()
            .and_utc();
        Recording {
            server: "nao".into(),
            region: None,
            game: "NetHack".into(),
            player: "TheLocehiliosan".into(),
            started_at,
            size_bytes: None,
            download_url: url.into(),
            cache_key: format!("nao|{url}"),
            source,
        }
    }

    #[test]
    fn dedups_recent_and_archive_variants() {
        let recent = rec(
            RecordingSource::Recent,
            "https://www.alt.org/nethack/userdata/t/TheLocehiliosan/ttyrec/2026-11-27.02:40:42.123.ttyrec.gz",
            "2026-11-27 02:40:42",
        );
        let archive_dl = rec(
            RecordingSource::Archive,
            "https://s3.amazonaws.com/bucket/2026-11-27.02:40:42.123.ttyrec.gz",
            "2026-11-27 02:40:42",
        );
        let archive_wrap = rec(
            RecordingSource::Archive,
            "https://www.alt.org/nethack/trd/?file=something",
            "2026-11-27 02:40:42",
        );
        assert!(recent.is_same_recording(&archive_dl));
        assert!(recent.is_same_recording(&archive_wrap));
        assert!(archive_dl.is_same_recording(&archive_wrap));
        assert!(recent.prefer_over(&archive_dl));
        assert!(archive_dl.prefer_over(&archive_wrap));
    }
}
