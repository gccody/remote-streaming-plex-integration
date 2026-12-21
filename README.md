<img src="assets/icon.svg" width="64" height="64" alt="">

# Remote-Streaming-Plex-Integration (`plexstream`)

Scrapes web pages, directory listings and playlists for video streams and mounts
them as a read-only FUSE filesystem laid out the way Plex expects:

```
/mnt/plexstream/
├── Movies/Big Buck Bunny (2008)/Big Buck Bunny (2008).mp4
└── TV Shows/Some Show/Season 01/Some Show - s01e02.mkv
```

Nothing is downloaded up front. When Plex (or anything else) reads a file, the
read is turned into HTTP Range requests against the original URL, so Plex can
scan, direct-play, transcode and seek these files like local media.

## How it works

| Module | Job |
| --- | --- |
| `sources.rs` | Scrapers: `static`, `m3u`, `index` (directory listings), `html` (CSS selectors + regex) |
| `http.rs` | Probes each URL for its size and Range support (Plex must be able to seek) |
| `naming.rs` | Parses release-style names (`Show.S01E02.1080p`, `Movie (2001)`) into Plex paths |
| `catalog.rs` | Runs sources, keeps each source's last good result in `catalog.json` |
| `reader.rs` | Chunked Range reader with an in-memory cache and read-ahead |
| `vfs.rs` | The FUSE filesystem (stable inodes, async reads) |
| `plex.rs` | Asks Plex to rescan the libraries inside the mount when files change |

A source that fails or suddenly returns nothing keeps its previous items, so a
site outage doesn't make Plex empty its library. Restarts mount instantly from
the saved catalog and refresh in the background.

## Docker (recommended)

Runs plexstream and Plex Media Server side by side. **Linux hosts only**: the
mount gets from the plexstream container to the host and into Plex through
mount propagation, which Docker Desktop on macOS/Windows doesn't support.

```sh
sudo mkdir -p /mnt/plexstream
cp docker/plexstream.toml plexstream.toml    # add your [[sources]]
PLEX_CLAIM=claim-xxxx docker compose up -d   # claim token: https://plex.tv/claim
```

Then, in Plex, add a **Movies** library on `/mnt/plexstream/library/Movies` and
a **TV Shows** library on `/mnt/plexstream/library/TV Shows`. To have new items
trigger a scan, uncomment `[plex]` in `plexstream.toml` and set `PLEX_TOKEN`
(see [finding your token](https://support.plex.tv/articles/204059436)).

Already running Plex elsewhere? Run only the `plexstream` service and give Plex
`/mnt/plexstream` (bind it with `:rslave` if Plex is in Docker).

The container needs `/dev/fuse`, `SYS_ADMIN` and `apparmor:unconfined` to
mount; `docker-compose.yml` sets them. Both containers bind the folder
`/mnt/plexstream` and the library is mounted inside it: binding the FUSE mount
itself would leave Plex with a dead mount whenever plexstream restarts.

The image is published to `ghcr.io/gccody/remote-streaming-plex-integration`
on every push to `main`; `docker compose build` builds it locally instead.

## Without Docker

```sh
cargo build --release
cp plexstream.example.toml plexstream.toml   # edit sources + mount_point
./target/release/plexstream -c plexstream.toml scrape   # dry run: prints what would be mounted
./target/release/plexstream -c plexstream.toml run      # mount and keep refreshing
```

Logging: `RUST_LOG=plexstream=debug`.

### Plex

1. Plex Media Server runs as its own user, so the mount needs `allow_other`:
   uncomment `user_allow_other` in `/etc/fuse.conf` (keep `allow_other = true`).
2. Add a **Movies** library on `<mount_point>/Movies` and a **TV Shows** library
   on `<mount_point>/TV Shows`.
3. Optional: set `[plex] url` and a token (or `PLEX_TOKEN`) so new items trigger a scan.
   If Plex sees the mount under another path, set `[plex] path` to that path.
4. Every byte Plex reads is fetched from the remote server, so in
   *Settings → Library* turn off **video preview thumbnails**, **intro/credit
   detection** and **extensive media analysis** for these libraries, or Plex
   will pull whole files in the background.
5. Turn off **Empty trash automatically after every scan** (*Settings →
   Library*), so a scan that runs while plexstream is down doesn't delete
   your library's metadata.

If Plex runs in Docker, bind the folder that *contains* the mount point with
`:rslave` propagation (see the Docker section for why).

### Running as a service

```ini
# ~/.config/systemd/user/plexstream.service
[Unit]
Description=plexstream
After=network-online.target

[Service]
ExecStart=%h/.cargo/bin/plexstream -c %h/.config/plexstream.toml run
ExecStopPost=-/usr/bin/fusermount3 -uz /mnt/plexstream
Restart=on-failure

[Install]
WantedBy=default.target
```

## Writing sources

Most sites can be handled with the `html` source in config (see
`plexstream.example.toml`): `item_selector` picks the items on a listing page,
`follow = true` opens each item page and finds the video with
`media_selector` or `media_regex`. Run `scrape` to check the result.

For a site that needs real logic (an API, tokens, JavaScript-built URLs), add a
variant to `SourceConfig` in `config.rs` and a function in `sources.rs` that
returns `Vec<Discovered>` (a name + a direct URL). Naming, probing, caching and
mounting are handled for you.

Only point this at content you have the right to stream.

## Limits

- Streams must be plain files served with HTTP Range support (MP4, MKV, WebM…).
  HLS/DASH (`.m3u8`/`.mpd`) and live streams are rejected at probe time; they'd
  need remuxing to become seekable files.
- Signed URLs that expire between refreshes fail until the next refresh;
  lower `refresh_interval_secs` for such sources.
- The chunk cache is memory only.

## Development

```sh
cargo test
# Local Range-capable server with directory listings, for testing sources:
python3 scripts/dev-server.py ./some-media-dir 8765
```
