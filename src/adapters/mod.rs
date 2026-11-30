pub mod hardfought;
pub mod nao;

use anyhow::Result;
use async_trait::async_trait;
use reqwest::Client;

use crate::recording::Recording;

#[derive(Debug, Clone)]
pub struct ArchivePage {
    pub recordings: Vec<Recording>,
    pub next_page: Option<u32>,
    /// Soft warning (e.g. Cloudflare blocked NAO browse); search should continue.
    pub warning: Option<String>,
}

#[async_trait]
pub trait ServerAdapter: Send + Sync {
    fn name(&self) -> &str;

    async fn list_recent(&self, client: &Client, player: &str) -> Result<Vec<Recording>>;

    /// Page is 1-based for archive UIs that use s3page=.
    async fn list_archive(
        &self,
        client: &Client,
        player: &str,
        page: u32,
    ) -> Result<ArchivePage>;
}

/// Map Hardfought config game display name → browse slug under `/nh/`.
pub fn hdf_browse_slug(display: &str) -> Option<&'static str> {
    match display {
        "NetHack 36x/37x-hdf" => Some("nethack"),
        "NetHack 343-hdf" => Some("nh343"),
        "TNNT" => Some("tnnt"),
        "NetHackathon" => Some("nethackathon"),
        _ => None,
    }
}
