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
| `sources.rs` | Scrapers: `static`, `m3u`, `index` (directory listings), `html` (CSS selectors + regex), `site` (AhoyList presets) |
| `sites/` | Presets for the movies & TV sites listed on ahoylist.net: catalog readers per site |
| `resolve.rs` | Turns a title into a playable stream through embed providers (and again when a signed URL expires) |
| `http.rs` | Probes each URL for its size and Range support (Plex must be able to seek); expands HLS playlists |
| `naming.rs` | Parses release-style names (`Show.S01E02.1080p`, `Movie (2001)`) into Plex paths |
| `catalog.rs` | Runs sources, keeps each source's last good result in `catalog.json` |
| `store.rs` | Content-addressed, zstd-compressed state files (indexes, segment lists) |
| `reader.rs` | Chunked Range reader with an in-memory cache and read-ahead |
| `vfs.rs` | The FUSE filesystem (stable inodes, async reads) |
| `plex.rs` | Asks Plex to rescan the libraries inside the mount when files change |
| `arr/` | Sonarr / Radarr integration: a Newznab indexer and a SABnzbd download client that "download" titles as links into the mount |

A source that fails or suddenly returns nothing keeps its previous items, so a
site outage doesn't make Plex empty its library. Restarts mount instantly from
the saved catalog and refresh in the background.

### Large catalogs

Checking a title (finding its stream, reading every segment's size, building
its index) takes a couple of seconds, so the catalog is built to do it rarely:

- A title is probed again only when its last check is `recheck_days` old
  (default 7); in between, refreshes reuse it and cost only the listing. An
  expired link is looked up again when the file is read. A title whose re-check
  fails is kept until its last good check is three `recheck_days` old.
- With `dedupe` (default on), a movie or episode listed by several sources
  (by TMDB id) is checked and shown once, by the first source to claim it; if
  that check fails, the next source that lists it takes over.
- A refresh that runs long saves and mounts what it has every 5 minutes (and
  asks Plex to scan), so titles show up during a first pass of thousands, and
  a restart resumes rather than starting over.
- `catalog.json` holds about 0.6 KB per title. HLS segment lists live in
  `<state_dir>/segments/` (10-40 KB per title) and fast-start indexes in
  `<state_dir>/index/` (0.2-1.2 MB per fragmented-MP4 title), both
  zstd-compressed, and are read only when a title is played.
- Probing is limited per stream host, across all titles: a few titles at a
  time, and `http.per_host_concurrency` segment requests to start with, which
  grows while the host keeps up and halves when it answers 403/429/5xx
  (hosts block bursts, then refuse everything for a while). Most HLS hosts
  don't list segment sizes, so a title costs one request per segment: 400 to
  6,000 of them. Playback never waits behind this.
- `max_show_episodes` on a site source skips shows with more episodes than
  that: TMDB's listings are full of daily soaps, talk and news shows with
  thousands of episodes each.

For a big library raise `max_items` (or set 0) on one or two sources rather
than enabling many presets: most presets list the same TMDB titles.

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

## Sonarr and Radarr

plexstream can act as an **indexer** and a **download client** for Sonarr and
Radarr. Tag a series or movie, and its "downloads" come from plexstream:
Sonarr and Radarr search, grab, import, rename and track them like any
download, but each file is a symlink into the mount. Nothing is downloaded;
Plex streams through the link.

```
Sonarr search ──> plexstream indexer: "Show.S01E02.1080p.WEB-DL-plexstream"
Sonarr grab   ──> plexstream download client: finds and probes the stream,
                  mounts it at <mount>/arr/<job>/..., puts a symlink to it in
                  complete_dir/<category>/<release>/
Sonarr import ──> moves the symlink into its root folder and renames it
Plex          ──> reads the link -> the mount -> HTTP Range requests
```

Series and movies without the tag keep using your other indexers and
download clients as before.

### Setup

1. Add to `plexstream.toml` and restart:

   ```toml
   [arr]
   listen = "0.0.0.0:8687"
   api_key = "pick-a-long-random-string"     # or PLEXSTREAM_API_KEY
   complete_dir = "/mnt/plexstream/downloads" # finished "downloads" (symlinks)
   # library_dirs = ["/media/tv", "/media/movies"]   # see "Cleaning up" below
   ```

2. In Sonarr and Radarr, *Settings → Tags*: create a tag, e.g. `stream`.
3. *Settings → Indexers → + → Newznab (Custom)*: URL `http://<plexstream
   host>:8687`, API path `/api`, the API key, categories `5000,5040` (Sonarr)
   or `2000,2040` (Radarr), and the tag `stream`.
4. *Settings → Download Clients → + → SABnzbd*: host and port of plexstream
   (`8687`), the API key, category `tv` (Sonarr) or `movies` (Radarr), and the
   tag `stream`. Leave *Remove Completed* on.
5. Give a series or movie the `stream` tag (when adding it, or with *Edit*).
   Searches for it now go to plexstream, and grabs are "downloaded" by it.
6. Point Plex at Sonarr's and Radarr's root folders. Optionally add
   *Settings → Connect → Plex Media Server* in Sonarr and Radarr so imports
   trigger a scan.

### What to know

- **Same paths everywhere.** The links are absolute paths into the mount,
  so Sonarr, Radarr and Plex must all see the mount at the same path (set
  `mount_path` when that path differs from plexstream's `mount_point`, e.g.
  in another container). Sonarr and Radarr must see `complete_dir` at the
  path plexstream uses too (or add a *Remote Path Mapping*). Sonarr and
  Radarr move the link itself, so `complete_dir` and the root folders don't
  need to be on the same filesystem.
- **What's offered.** Searches by TMDB id (Sonarr v4 and Radarr send it), by
  TVDB id (mapped through Sonarr's metadata service) or by name. A movie is
  offered once released, an episode once aired, and only when a stream
  provider lists it (`check_availability`). Episodes use TMDB numbering,
  which matches TVDB for most shows; daily shows and anime absolute
  numbering aren't supported.
- **Quality.** Releases are named with `quality` (`1080p.WEB-DL`) and sized
  at `mb_per_minute` (20 MB) per minute of running time, because the stream
  isn't probed until it's grabbed. After import Sonarr and Radarr read the
  real resolution from the file. A grab takes seconds, or a couple of
  minutes for HLS hosts that make every segment be probed.
- **New episodes.** The RSS feed lists episodes aired in the last 14 days of
  shows grabbed through plexstream before (episodes grabbed already are left
  out), so new episodes of tagged shows are grabbed as they air.
- **Expiring links** are renewed when a read fails, and each grabbed stream
  is checked again every `recheck_days`.
- **Cleaning up.** A grab stays mounted after it leaves the download
  client's history, since the library links to it. With `library_dirs` set to
  Sonarr's and Radarr's root folders, a grab that nothing there links to any
  more (deleted or upgraded in Sonarr/Radarr) is dropped a day after it
  finished. Without it, grabs stay mounted (about 1 KB of state each, plus
  the HLS segment list).

In Docker, put `complete_dir` inside the shared `/mnt/plexstream` folder (as
in `docker/plexstream.toml`) and give the Sonarr and Radarr containers the
same `/mnt/plexstream:/mnt/plexstream:rslave` bind as Plex; reach plexstream
at `http://plexstream:8687` on the compose network. Plex must see Sonarr's
and Radarr's root folders at the paths they use.

## Writing sources

Most sites can be handled with the `html` source in config (see
`plexstream.example.toml`): `item_selector` picks the items on a listing page,
`follow = true` opens each item page and finds the video with
`media_selector` or `media_regex`. Run `scrape` to check the result.

For a site that needs real logic (an API, tokens, JavaScript-built URLs), add a
variant to `SourceConfig` in `config.rs` and a function in `sources.rs` that
returns `Vec<Discovered>` (a name + a direct URL). Naming, probing, caching and
mounting are handled for you.

### Site presets

`type = "site"` selects one of the movies & TV sites from
<https://ahoylist.net/movies-and-tv-shows> by preset id:

```toml
[[sources]]
type = "site"
name = "cno"
preset = "cno"
max_items = 100      # 0 = unlimited; default 100
# max_show_episodes = 300   # skip longer shows (daily soaps, talk shows); 0 = no limit
# base = "https://new-domain.example/"   # optional home-URL override
```

Most of these sites don't host files: they list titles by TMDB id and play
them through third-party embed providers that hand out short-lived signed URLs.
So a preset has two halves:

- a **catalog reader** for the site (its JSON API, listing pages, sitemaps or
  item pages), which yields TMDB ids or site-specific keys; and
- a **resolver**: the shared embed providers in `resolve.rs` (the site's own
  first), or the site's own backend.

Streams are resolved when the catalog is scraped and resolved again when a
signed URL stops working during playback (at most once a minute per file). A
replacement stream must have exactly the same size, since Plex already knows
the file; if none does, reads fail until the next refresh. Titles, years and
episode lists for TMDB ids come from cno.to's open TMDB mirror.

Shared providers, tried in this order after a site's own: `cno` (cno.to's HLS
server, up to 4K), `mapple` (mapple.fun, proof-of-work sessions, 1080p HLS
signed for about a year), `punkflix` (MKV remux or HLS), `vidrock` (AES-GCM
wrapped HLS URLs), `vidrift` (HLS with TS segments disguised as images) and
`braflix` (480p MP4). `cinemaos` (direct MKV/MP4 downloads) is used only by its
own preset. A stream is rejected if it is a preview (HLS shorter than 60% of the
TMDB runtime), an image or a separate-audio or encrypted HLS rendition, so the
next provider gets a turn.

| Preset | Catalog | Streams |
| --- | --- | --- |
| `cno` | browse API | cno |
| `mapple` | its TMDB proxy | mapple |
| `7movies`, `dacify`, `ramoflix` | discover API / WordPress API | vidrift first |
| `primeshows`, `reelix` | TMDB proxy / listing pages | vidrock first |
| `moviepire` | browse API | braflix, vidrock first |
| `cinemaos` | its TMDB API | its download API first |
| `movy`, `latestmovies`, `hokejatv`, `stellar`, `cinebytv`, `willowmovies`, `wmovies`, `hydrahd`, `vidplay`, `primewire`, `onionplay`, `hdtoday24` | the site's catalog | shared providers (the sites' own players need a browser) |
| `fmoviess`, `soap2dayhd`, `123moviesfree`, `yesmovies` | the site's catalog | the shared ployan player backend (AES-GCM tokens), falling back to the providers |
| `goojara` | movie and episode listings | Wootly / DoodStream direct MP4s |

These presets are registered but refuse to run, with the reason in the error:

- Cloudflare challenge: `doraby`, `popcornmovies`, `rivestream`, `nepu`,
  `lemovie`, `ridomovie`
- captcha or proof-of-work in the browser: `lookmovie2` (reCAPTCHA),
  `azmovies` (Turnstile), `dulo` (Cap.js + Turnstile), `moviebite`
- keys derived in WASM or obfuscated in-browser scrapers: `flixer`, `aether`
- `pressplayz` (server-action catalog), `m4uhd` (IMDb-only, VM-obfuscated
  players), `flickermini` (no catalog of its own), `officialmoviebox`
  (region-locked), `shuttletv` (down)

Sites move domains often; `base` points a preset at a new one. Adding a site is
one entry in `PRESETS` in `sites/mod.rs`.

The HTTP client sends a desktop Chrome user agent by default, since several
providers reject anything else. `[http] max_video_height` caps the HLS variant
picked (for example `1080`; 0 = the best).

### HLS streams

HTTPS `.m3u8` streams are supported by expanding the playlist into its media
segments and exposing their concatenation as one seekable virtual `.ts` (or
`.mp4` for fragmented-MP4) file; the container is detected from the segment
bytes, not the URL, and segments with an image header in front of the
MPEG-TS data are read past it. Variant playlists use the highest-bandwidth
variant that keeps its audio in the same stream (and fits
`max_video_height`); `EXT-X-BYTERANGE`/`EXT-X-MAP` are handled.

Fragmented-MP4 HLS is served as a regular fast-start MP4. A fragmented file
has no sample index, so a browser has to walk every fragment (one request
each) before it can seek or even start; that took minutes for a 4K film.
At probe time plexstream reads each fragment's `moof` header once, builds a
full `moov` index from them, and serves `[ftyp][moov][mdat header]` from a
small zstd-compressed file in `<state_dir>/index/`, followed by the original
segments as the `mdat` payload. The index is as big as any MP4's (a 2.4-hour
4K film's is 5.8 MB, 1.2 MB on disk) and is decompressed in memory when read. Nothing is re-encoded or downloaded ahead; players open and
seek with one or two requests, like any MP4 on the web.
Encrypted (AES-128/SAMPLE-AES) and DASH (`.mpd`) streams are not.

Only point this at content you have the right to stream.

## Limits

- Streams must be plain files served with HTTP Range support (MP4, MKV, WebM…)
  or unencrypted HLS playlists (expanded into concatenated segments). DASH
  (`.mpd`), encrypted HLS and live streams are rejected at probe time.
- Signed URLs from `site` presets are renewed on failure, but only with a
  stream of the same size; other sources' expiring URLs fail until the next
  refresh, so lower `refresh_interval_secs` for them.
- The chunk cache is memory only.

## Development

```sh
cargo test
# Local Range-capable server with directory listings, for testing sources:
python3 scripts/dev-server.py ./some-media-dir 8765
```
