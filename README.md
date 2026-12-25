<img src="assets/icon.svg" width="64" height="64" alt="">

# Remote-Streaming-Plex-Integration (`plexstream`)

A media manager for Plex in one program. People ask for movies and shows, the
right people approve, and the title can be streamed minutes later. If it is to
be kept, a high quality copy is downloaded in the background, converted to
something every device plays, given subtitles, and put in the stream's place.

It does the work of Overseerr, Radarr, Sonarr, Bazarr and Tdarr, see
[The media manager](#the-media-manager). It can also just mount: what its
sources list shows up as files, without the manager and without saving anything.

Underneath, it finds video streams on web pages, directory listings and
playlists and mounts them as a read-only FUSE filesystem laid out the way Plex
expects:

```
/mnt/plexstream/
├── Movies/Big Buck Bunny (2008)/Big Buck Bunny (2008).mp4
└── TV Shows/Some Show/Season 01/Some Show - s01e02.mkv
```

Nothing is downloaded up front. When Plex (or anything else) reads a file, the
read is turned into HTTP Range requests against the original URL, so Plex can
scan, direct-play, transcode and seek these files like local media.

## The media manager

```
request ─▶ approval ─▶ online: a link to a stream, in Plex within minutes
                          │
                          └─ "on the server"? ─▶ download ─▶ convert ─▶ subtitles ─▶ file replaces the link
```

1. **Request.** People sign in (with a password, or with Plex), search, and
   request a movie, a whole show or some seasons.
2. **Approval.** Under *Settings → General* you list the roles that must
   approve, in order (say *Parent*, then *Manager*). Without a chain, anyone who
   may approve requests can. An admin's approval settles it at once; nobody else
   approves their own requests. Roles can also skip approval, and have limits on
   how much they request.
3. **Online.** The title is found on your own servers, your `[[sources]]` or the
   built-in providers, and a link to the stream is put in the library. Plex is
   told to scan. For *online only* titles this is all.
4. **On the server.** People whose role allows it choose this per title or
   season, and can change their mind. In the background, plexstream searches your
   indexers (Torznab and Newznab: Prowlarr, Jackett, NZBHydra2), picks the best
   release for the quality profile, and hands it to qBittorrent, Transmission or
   SABnzbd. Broken, fake or stalled downloads go on a blocklist, and the next
   release is tried. If there is no release at all, the stream itself is saved.
5. **Conversion.** The file becomes an MP4 with H.264 video (or HEVC or AV1), a
   stereo AAC track and a 5.1 track, ready to stream. HDR becomes SDR, and video
   that already fits is copied as it is. NVIDIA, Intel and AMD encoders are used
   when they work. The result is checked before it is used.
6. **Subtitles** come from the release, or from OpenSubtitles.com, SubDL and
   Gestdown.
7. **The swap.** The file takes the link's name, once nobody has watched the
   stream for 5 minutes. To Plex it is the same movie, so what was watched stays
   watched.

New episodes of a requested show go through steps 3 to 7 as they air.

### Setting it up

Put a `[server]` section in `plexstream.toml` (the example files have one), start
plexstream, open `http://<machine>:8688` and create the admin account. **Do that
right away:** whoever opens the page first gets to. Then, under *Settings*:

| Page | What it needs |
| --- | --- |
| General | A free TMDB API key (recommended), and who approves |
| Streaming | Your own servers and providers to look for streams on |
| Downloads | Indexers and download clients; without them, streams are saved instead |
| Quality | Profiles for releases, and what files are converted to |
| Subtitles | Languages and accounts |
| Plex | The server's address and token, and signing in with Plex |
| Notifications | Discord, ntfy or any webhook |

Every service has a *Test* button. In Plex, add `<library_dir>/Movies` and
`<library_dir>/TV Shows` as libraries.

- plexstream, Plex and the download clients should see files at the same paths.
  Where they don't, there are settings to translate them. Plex needs to see
  both `library_dir` and `mount_point`, since the library links to the mount.
- For access from outside your home, use a reverse proxy with HTTPS and set
  `trust_proxy = true`.
- Films you already have can be taken in under *Settings → System*. Name their
  folders `Title (Year)` or `Title (Year) {tmdb-123}`. Files plexstream didn't
  put there or take in are never replaced or deleted, and neither are torrents
  your client had before.
- `library_dir` gets a marker file, `.plexstream`. If it is missing later, the
  disk probably isn't mounted, and nothing is written or deleted until it is back.
- Settings, accounts and history are in `<state_dir>/manager.db` (SQLite), readable
  by its owner only since it holds your API keys. Back it up by copying it while
  plexstream is stopped.

### Permissions

A role is a set of these, plus limits on requests. *Admin*, *Manager*, *Trusted*
and *Member* are there from the start, and all but *Admin* can be changed.

| Permission | Allows |
| --- | --- |
| `request_movies`, `request_tv` | Requesting |
| `auto_approve` | Getting requests without approval |
| `choose_storage` | Choosing *online only* or *on the server* for one's own titles |
| `approve_requests` | Seeing everyone's requests, and deciding on them |
| `manage_library` | Changing and removing titles, picking releases, seeing downloads |
| `manage_users` | Adding people and changing their roles (not beyond one's own, and not into a role that approves requests) |
| `admin` | Everything, settings included |

### API

The web UI uses a JSON API under `/api/v1`, open to scripts with the key from
*Settings → System*: `curl -H "X-Api-Key: …" http://localhost:8688/api/v1/requests`.
The routes are listed in `src/manager/api/mod.rs`. `/health` answers `ok`.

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
| `manager/` | The media manager; one module per step (`requests`, `online`, `acquire`, `process`, …), described in `manager/mod.rs` |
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
cp docker/plexstream.toml plexstream.toml
PLEX_CLAIM=claim-xxxx docker compose up -d   # claim token: https://plex.tv/claim
```

Open <http://localhost:8688> and create the admin account, then, in Plex, add a
**Movies** library on `/library/Movies` and a **TV Shows** library on
`/library/TV Shows`. The library is `./library` on the host; set `LIBRARY_DIR`
for another place. `docker compose --profile downloads up -d` also starts
Prowlarr, qBittorrent and SABnzbd; add them under *Settings → Downloads*. (SABnzbd
only answers to names on its `host_whitelist`: add `sabnzbd`.)

Titles of your own `[[sources]]` don't go through the manager; add libraries on
`/mnt/plexstream/library/Movies` and `/mnt/plexstream/library/TV Shows` for them. To have new ones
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

Needs FUSE 3 and, for the media manager, ffmpeg.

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

The manager's end-to-end test runs the real program with a real qBittorrent (and
SABnzbd and Plex, if you have them) against stand-ins for everything on the
internet: requests, approvals, streams, downloads, conversion, subtitles, crashes
and broken services. It needs ffmpeg, `qbittorrent-nox` and Python; see the top of
`tests/e2e/run.py`.

```sh
python3 tests/e2e/run.py
cargo test
# Local Range-capable server with directory listings, for testing sources:
python3 scripts/dev-server.py ./some-media-dir 8765
```
