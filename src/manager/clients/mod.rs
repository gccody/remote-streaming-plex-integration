//! Download clients: programs that fetch torrents and NZBs for us.
//!
//! Each client is a module with the same five calls; [`Client`] picks one.
//! Adding a client = a module, a [`ClientKind`] and an arm in each `match`.

mod qbittorrent;
mod sabnzbd;
mod torrent;
mod transmission;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;

use super::indexers::Fetched;
use super::settings::{self, ClientKind};

/// Where a download stands.
#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// The client doesn't know it (any more).
    Gone,
    Active {
        /// 0 to 1.
        progress: f64,
        /// Paused, queued or being checked: it isn't supposed to advance.
        waiting: bool,
    },
    /// Finished; `path` is its file or folder, as the client sees it.
    Complete { path: PathBuf, seeding: bool },
    /// The download is no good.
    Failed(String),
    /// The client can't go on, whatever the release (disk full...).
    Stuck(String),
}

/// A download handed to a client.
pub struct Added {
    /// The client's id for it.
    pub id: String,
    /// The client had it already, for somebody else.
    pub existed: bool,
}

pub struct Client {
    cfg: settings::Client,
    http: reqwest::Client,
}

impl Client {
    pub fn new(cfg: settings::Client) -> Result<Self> {
        Ok(Self {
            cfg,
            http: reqwest::Client::builder()
                .cookie_store(true)
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .build()?,
        })
    }

    pub fn id(&self) -> &str {
        &self.cfg.id
    }

    pub fn name(&self) -> &str {
        &self.cfg.name
    }

    fn base(&self) -> &str {
        self.cfg.url.trim_end_matches('/')
    }

    /// Check the address and credentials. Returns the client's version.
    pub async fn test(&self) -> Result<String> {
        match self.cfg.kind {
            ClientKind::Qbittorrent => qbittorrent::test(self).await,
            ClientKind::Transmission => transmission::test(self).await,
            ClientKind::Sabnzbd => sabnzbd::test(self).await,
        }
    }

    /// Start a download.
    pub async fn add(&self, what: &Fetched, name: &str) -> Result<Added> {
        match self.cfg.kind {
            ClientKind::Qbittorrent => qbittorrent::add(self, what).await,
            ClientKind::Transmission => transmission::add(self, what).await,
            ClientKind::Sabnzbd => sabnzbd::add(self, what, name).await,
        }
    }

    pub async fn status(&self, id: &str) -> Result<Status> {
        let s = match self.cfg.kind {
            ClientKind::Qbittorrent => qbittorrent::status(self, id).await,
            ClientKind::Transmission => transmission::status(self, id).await,
            ClientKind::Sabnzbd => sabnzbd::status(self, id).await,
        }?;
        Ok(match s {
            Status::Complete { path, seeding } => Status::Complete {
                path: self.local(path),
                seeding,
            },
            s => s,
        })
    }

    /// Forget a download and delete its files.
    pub async fn remove(&self, id: &str) -> Result<()> {
        match self.cfg.kind {
            ClientKind::Qbittorrent => qbittorrent::remove(self, id).await,
            ClientKind::Transmission => transmission::remove(self, id).await,
            ClientKind::Sabnzbd => sabnzbd::remove(self, id).await,
        }
    }

    /// A path the client reported, as seen from here.
    fn local(&self, path: PathBuf) -> PathBuf {
        if self.cfg.remote_path.is_empty() {
            return path;
        }
        match path.strip_prefix(&self.cfg.remote_path) {
            Ok(rest) if rest.as_os_str().is_empty() => PathBuf::from(&self.cfg.local_path),
            Ok(rest) => PathBuf::from(&self.cfg.local_path).join(rest),
            Err(_) => path,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_paths() {
        let c = Client::new(settings::Client {
            remote_path: "/downloads".into(),
            local_path: "/srv/dl".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            c.local("/downloads/a/b.mkv".into()),
            PathBuf::from("/srv/dl/a/b.mkv")
        );
        assert_eq!(c.local("/downloads".into()), PathBuf::from("/srv/dl"));
        assert_eq!(c.local("/other/a".into()), PathBuf::from("/other/a"));
    }
}
