mod arr;
mod catalog;
mod config;
mod dates;
mod fmp4;
mod http;
mod manager;
mod naming;
mod plex;
mod reader;
mod resolve;
mod sites;
mod sources;
mod store;
mod stream;
mod vfs;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use fuser::{MountOption, SessionACL};
use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info, warn};

use crate::catalog::{Catalog, FileEntry};
use crate::config::Config;

#[derive(Parser)]
#[command(
    version,
    about = "Scrape web streams and mount them as a Plex-ready virtual filesystem"
)]
struct Cli {
    /// Path to the TOML config (or set PLEXSTREAM_CONFIG).
    #[arg(
        short,
        long,
        env = "PLEXSTREAM_CONFIG",
        default_value = "plexstream.toml",
        global = true
    )]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Mount the filesystem and keep it up to date.
    Run,
    /// Scrape every source once and print the files that would be mounted.
    Scrape,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "plexstream=info".into()),
        )
        .init();
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)?;
    match cli.command {
        Command::Run => run(cfg).await,
        Command::Scrape => scrape(cfg).await,
    }
}

async fn scrape(cfg: Config) -> Result<()> {
    let http = http::Http::new(&cfg.http)?.with_index_dir(cfg.index_dir());
    let mut catalog = Catalog::new(&cfg, http)?;
    catalog.refresh(|_| {}).await?;
    let files = catalog.files();
    for (path, f) in &files {
        println!("{:>10}  {}  <- {}", human(f.size), path.display(), f.url);
    }
    println!("{} files", files.len());
    Ok(())
}

async fn run(cfg: Config) -> Result<()> {
    let http = http::Http::new(&cfg.http)?.with_index_dir(cfg.index_dir());
    let reader = reader::Reader::new(http.clone(), &cfg.cache);
    let mut catalog = Catalog::new(&cfg, http.clone())?;
    let shared = vfs::Shared::new();
    let mount = Arc::new(Mount {
        shared: shared.clone(),
        catalog: Mutex::default(),
        arr: OnceLock::new(),
        manager: OnceLock::new(),
    });
    if let Some(arr_cfg) = &cfg.arr {
        let m = mount.clone();
        let arr = arr::Arr::new(&cfg, arr_cfg, &http, move || {
            m.publish(None);
        })?;
        let _ = mount.arr.set(arr.clone());
        tokio::spawn(async move {
            if let Err(e) = arr.run().await {
                error!("Sonarr/Radarr API stopped: {e:#}");
            }
        });
    }

    if let Some(server) = &cfg.server {
        let (publish, sources) = (mount.clone(), mount.clone());
        let host = manager::Host {
            http: http.clone(),
            reader: reader.clone(),
            publish: Box::new(move || {
                publish.publish(None);
            }),
            sources: Box::new(move || sources.catalog.lock().unwrap().clone()),
        };
        let _ = mount
            .manager
            .set(manager::Manager::new(&cfg, server, host)?);
    }

    // Mount straight away with what the last run found; refresh afterwards.
    let initial = catalog.files();
    info!("{} files from the saved catalog", initial.len());
    mount.publish(Some(initial));

    prepare_mount_point(&cfg.mount_point)?;
    let mut opts = fuser::Config::default();
    opts.mount_options = vec![
        MountOption::FSName("plexstream".into()),
        MountOption::Subtype("plexstream".into()),
        MountOption::RO,
        MountOption::NoExec,
        MountOption::NoSuid,
        MountOption::DefaultPermissions,
    ];
    opts.acl = if cfg.allow_other {
        SessionACL::All
    } else {
        SessionACL::Owner
    };
    let fs = vfs::Vfs::new(shared.clone(), reader, tokio::runtime::Handle::current());
    let session = fuser::spawn_mount(fs, &cfg.mount_point, &opts).with_context(|| {
        let hint = if cfg.allow_other {
            " (allow_other needs `user_allow_other` in /etc/fuse.conf)"
        } else {
            ""
        };
        format!("mounting {}{hint}", cfg.mount_point.display())
    })?;
    info!("mounted at {}", cfg.mount_point.display());
    // Only now: its links lead into the mount.
    let mut manager = tokio::spawn({
        let m = mount.manager.get().cloned();
        async move {
            match m {
                Some(m) => m.run().await.inspect_err(|e| error!("manager: {e:#}")),
                None => std::future::pending().await,
            }
        }
    });

    let mut sigterm = signal(SignalKind::terminate())?;
    let interval = Duration::from_secs(cfg.refresh_interval_secs.max(60));
    // Scan once at startup, and keep retrying a scan that failed (Plex may
    // start after us, or be restarting) until one goes through.
    let mut scan_pending = true;
    loop {
        // A long refresh publishes what it has found every few minutes.
        let progress = |files: Vec<_>| {
            if mount.publish(Some(files.clone())) {
                info!("{} files mounted so far", files.len());
                if let Some(plex) = cfg.plex.clone() {
                    let client = http.client.clone();
                    let path = plex.path.clone().unwrap_or_else(|| cfg.mount_point.clone());
                    tokio::spawn(async move {
                        if let Err(e) = plex::scan(&client, &plex, &path).await {
                            warn!("Plex scan: {e:#}");
                        }
                    });
                }
            }
        };
        match catalog.refresh(progress).await {
            Ok(()) => {
                let files = catalog.files();
                let changed = mount.publish(Some(files.clone()));
                info!(
                    "{} files mounted{}",
                    files.len(),
                    if changed { " (changed)" } else { "" }
                );
                scan_pending |= changed;
            }
            Err(e) => error!("refresh failed: {e:#}"),
        }
        if scan_pending && let Some(plex) = &cfg.plex {
            match plex::scan(
                &http.client,
                plex,
                plex.path.as_ref().unwrap_or(&cfg.mount_point),
            )
            .await
            {
                Ok(_) => scan_pending = false,
                Err(e) => warn!("Plex scan (will retry next refresh): {e:#}"),
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = tokio::signal::ctrl_c() => break,
            _ = sigterm.recv() => break,
            r = &mut manager => {
                drop(session);
                return r.context("the manager crashed")?;
            }
        }
    }
    info!("unmounting");
    drop(session);
    Ok(())
}

/// What the filesystem shows: the catalog's files, the titles Sonarr and
/// Radarr grabbed, and the manager's streams.
struct Mount {
    shared: Arc<vfs::Shared>,
    catalog: Mutex<Vec<(PathBuf, Arc<FileEntry>)>>,
    arr: OnceLock<Arc<arr::Arr>>,
    manager: OnceLock<Arc<manager::Manager>>,
}

impl Mount {
    /// Publish, with a new catalog file list if given. Returns true if the
    /// set of files changed.
    fn publish(&self, catalog: Option<Vec<(PathBuf, Arc<FileEntry>)>>) -> bool {
        let mut current = self.catalog.lock().unwrap();
        if let Some(files) = catalog {
            *current = files;
        }
        let mut all = current.clone();
        if let Some(arr) = self.arr.get() {
            all.extend(arr.files());
        }
        if let Some(m) = self.manager.get() {
            match m.files() {
                Ok(files) => all.extend(files),
                Err(e) => {
                    error!("listing streams: {e:#}");
                    // Keep what is mounted.
                    return false;
                }
            }
        }
        self.shared.publish(&all)
    }
}

/// Create the mount point, and clear a mount left behind by a crashed run.
fn prepare_mount_point(path: &Path) -> Result<()> {
    if let Err(e) = std::fs::metadata(path)
        && e.raw_os_error() == Some(libc::ENOTCONN)
    {
        warn!("clearing stale mount at {}", path.display());
        std::process::Command::new("fusermount3")
            .arg("-uz")
            .arg(path)
            .status()?;
    }
    std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))
}

fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}
