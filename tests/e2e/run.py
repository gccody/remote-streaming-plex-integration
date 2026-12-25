#!/usr/bin/env python3
"""End-to-end test: the real plexstream program, qBittorrent, SABnzbd, ffmpeg
and a FUSE mount, against a fake internet (services.py).

    cargo build && python3 tests/e2e/run.py

Needs ffmpeg, fuse3 and qbittorrent-nox. Optional, through the environment:
  SABNZBD="python /path/SABnzbd.py"  to test Usenet downloads
  PLEX=http://127.0.0.1:32400        to use a real Plex server (one that needs no
                                     token; libraries are made and removed)
Options: --work DIR (kept), --keep (leave everything running at the end),
--encoder NAME, --only PART (run one part, and what it needs)."""

import argparse
import base64
import glob
import hashlib
import json
import os
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor

import services
from services import INDEXER_KEY, SUBS_KEY, TMDB_KEY, World, make_torrent, post_to_usenet

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def srt(source):
    """Subtitles that say where they came from."""
    return "".join(
        f"{n}\n00:00:{n * 3:02},000 --> 00:00:{n * 3 + 2:02},000\nLine {n} of the {source} subtitles.\n\n"
        for n in range(1, 13)
    )


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def until(what, f, seconds=60, every=0.25):
    end = time.time() + seconds
    while time.time() < end:
        v = f()
        if v:
            return v
        time.sleep(every)
    raise AssertionError(f"timed out after {seconds} s waiting for: {what}")


class Refused(Exception):
    def __init__(self, status, message):
        super().__init__(f"HTTP {status}: {message}")
        self.status, self.message = status, message


class Person:
    """A browser: keeps a session cookie."""

    def __init__(self, base, key=None):
        self.base, self.cookie, self.key = base, None, key

    def __call__(self, method, path, body=None, headers=None):
        h = {"X-Plexstream": "1", "Content-Type": "application/json"} if headers is None else headers
        if self.cookie:
            h = h | {"Cookie": self.cookie}
        if self.key:
            h = h | {"X-Api-Key": self.key}
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(self.base + "/api/v1" + path, data, h, method=method)
        try:
            with urllib.request.urlopen(req, timeout=120) as r:
                if c := r.headers.get("Set-Cookie"):
                    self.cookie = c.split(";")[0]
                return json.load(r)
        except urllib.error.HTTPError as e:
            text = e.read().decode()
            try:
                text = json.loads(text)["error"]
            except (ValueError, KeyError):
                pass
            raise Refused(e.code, text) from None

    def refused(self, status, *a, **k):
        try:
            v = self(*a, **k)
        except Refused as e:
            assert e.status == status, f"{a[:2]}: expected {status}, got {e}"
            return e.message
        raise AssertionError(f"{a[:2]} was allowed: {v}")


# ----------------------------------------------------------------------- media


def ffmpeg(*args):
    subprocess.run(["ffmpeg", "-v", "error", "-y", *map(str, args)], check=True)


def probe(path):
    out = subprocess.check_output(
        ["ffprobe", "-v", "error", "-show_format", "-show_streams", "-of", "json", path]
    )
    return json.loads(out)


def make_media(d):
    """Test footage. Kept between runs."""
    if os.path.exists(f"{d}/done"):
        return
    os.makedirs(f"{d}/hls", exist_ok=True)
    subs = f"{d}/embedded.srt"
    open(subs, "w").write(srt("embedded"))

    def clip(out, seconds, size, tone, *codec, extra=(), maps=()):
        ffmpeg("-f", "lavfi", "-i", f"testsrc2=s={size}:r=24:d={seconds}", "-f", "lavfi", "-i",
               f"sine=f={tone}:d={seconds}", *extra, "-map", "0:v", "-map", "1:a", *maps, *codec, out)

    h264 = ("-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-c:a", "aac", "-movflags", "+faststart")
    clip(f"{d}/online.mp4", 45, "1280x720", 440, *h264)
    clip(f"{d}/online2.mp4", 45, "1280x720", 550, *h264)
    ffmpeg("-i", f"{d}/online.mp4", "-c", "copy", "-f", "hls", "-hls_time", "6", "-hls_playlist_type", "vod",
           "-hls_segment_type", "fmp4", f"{d}/hls/index.m3u8")
    # What releases look like: 10-bit HEVC, surround sound, a subtitle track.
    hevc = ("-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "log-level=error", "-pix_fmt", "yuv420p10le",
            "-c:a", "ac3", "-ac", "6", "-metadata:s:a:0", "language=eng")
    clip(f"{d}/film.mkv", 45, "1920x1080", 660, *hevc, "-c:s", "srt", "-metadata:s:s:0", "language=eng",
         extra=("-i", subs), maps=("-map", "2:s"))
    clip(f"{d}/episode.mkv", 45, "1280x720", 330, *hevc)
    clip(f"{d}/trailer.mkv", 8, "640x360", 330, *hevc)
    open(f"{d}/done", "w").close()


# ------------------------------------------------------------------- the world


class Lab:
    def __init__(self, args):
        self.args = args
        self.work = args.work or tempfile.mkdtemp(prefix="plexstream-e2e-", dir=os.environ.get("TMPDIR"))
        self.procs = {}
        os.makedirs(self.work, exist_ok=True)
        # The mount of a run that crashed.
        subprocess.run(["fusermount3", "-uz", f"{self.work}/mount"], stderr=subprocess.DEVNULL)
        for d in ("library", "stream", "state", "tmp", "dl", "qbt", "sab", "site"):
            shutil.rmtree(f"{self.work}/{d}", ignore_errors=True)
        for d in ("media", "library", "dl/torrents", "dl/usenet", "site"):
            os.makedirs(f"{self.work}/{d}", exist_ok=True)
        print("making test footage...", flush=True)
        make_media(f"{self.work}/media")
        for f in os.listdir(f"{self.work}/media"):
            os.symlink(f"{self.work}/media/{f}", f"{self.work}/site/{f}")
        self.world = World(f"{self.work}/site")
        # Symlinks in the site lead outside it.
        self.world.files = f"{self.work}"
        self.world.library = f"{self.work}/library"
        self.net = services.serve_http(self.world)
        self.nntp = services.serve_nntp(self.world)
        self.plex = os.environ.get("PLEX") or f"{self.net}/plex"
        self.real_plex = "PLEX" in os.environ
        self.sab = shlex.split(os.environ.get("SABNZBD", ""))
        self.port = free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        self.start_qbittorrent()
        if self.sab:
            self.start_sabnzbd()
        self.write_config()
        self.start_plexstream()

    def path(self, *p):
        return os.path.join(self.work, *p)

    def spawn(self, name, cmd, **kw):
        log = open(self.path(f"{name}.log"), "a")
        self.procs[name] = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT, **kw)

    def start_qbittorrent(self):
        self.qbt_port = free_port()
        salt = b"0123456789abcdef"
        key = hashlib.pbkdf2_hmac("sha512", b"torrents", salt, 100_000)
        conf = self.path("qbt/qBittorrent/config")
        os.makedirs(conf)
        with open(f"{conf}/qBittorrent.conf", "w") as f:
            f.write(
                "[LegalNotice]\nAccepted=true\n[BitTorrent]\n"
                f"Session\\DefaultSavePath={self.path('dl/torrents')}\n"
                "Session\\DHTEnabled=false\nSession\\LSDEnabled=false\nSession\\PeXEnabled=false\n"
                f"Session\\SSRFMitigation=false\nSession\\Port={free_port()}\nSession\\Interface=lo\nSession\\InterfaceName=lo\n"
                "[Preferences]\nWebUI\\Address=127.0.0.1\nWebUI\\Username=admin\nWebUI\\LocalHostAuth=true\n"
                f'WebUI\\Password_PBKDF2="@ByteArray({base64.b64encode(salt).decode()}:{base64.b64encode(key).decode()})"\n'
            )
        self.spawn("qbittorrent", ["qbittorrent-nox", f"--profile={self.path('qbt')}", f"--webui-port={self.qbt_port}"])

    def start_sabnzbd(self):
        self.sab_port = free_port()
        os.makedirs(self.path("sab"))
        with open(self.path("sab/sabnzbd.ini"), "w") as f:
            f.write(
                f"[misc]\nhost = 127.0.0.1\nport = {self.sab_port}\napi_key = sab-key\nnzb_key = nzb-key\n"
                f"download_dir = {self.path('dl/usenet/tmp')}\ncomplete_dir = {self.path('dl/usenet/done')}\n"
                "auto_browser = 0\ncheck_new_rel = 0\ndirect_unpack = 0\nquick_check_ext_ignore = nfo,\n"
                f"[servers]\n[[fake]]\nname = fake\nhost = 127.0.0.1\nport = {self.nntp}\nconnections = 4\nssl = 0\nenable = 1\n"
                "[categories]\n[[*]]\nname = *\npp = 3\n[[plexstream]]\nname = plexstream\ndir = plexstream\npp = 3\n"
            )
        self.spawn("sabnzbd", [*self.sab, "-f", self.path("sab/sabnzbd.ini"), "-b", "0", "--disable-file-log"])

    def write_config(self):
        with open(self.path("plexstream.toml"), "w") as f:
            f.write(
                f'mount_point = "{self.path("mount")}"\nstate_dir = "{self.path("state")}"\nallow_other = false\n'
                f'[server]\nlisten = "127.0.0.1:{self.port}"\nlibrary_dir = "{self.path("library")}"\n'
                f'work_dir = "{self.path("tmp")}"\n'
                f'[[sources]]\ntype = "static"\nname = "mine"\n'
                f'items = [{{ title = "Listed Film (2005)", url = "{self.net}/files/media/online2.mp4" }}]\n'
            )

    def start_plexstream(self):
        self.spawn(
            "plexstream",
            [self.args.binary, "-c", self.path("plexstream.toml"), "run"],
            env=os.environ | {"RUST_LOG": "plexstream=debug", "PLEXSTREAM_PLEX_TV": f"{self.net}/plextv", "NO_COLOR": "1"},
        )

        def up():
            assert self.procs["plexstream"].poll() is None, "plexstream exited; see plexstream.log"
            try:
                return urllib.request.urlopen(self.url + "/health", timeout=2).read() == b"ok"
            except OSError:
                return False

        until("plexstream to start", up, 20)

    def kill_plexstream(self, sig=signal.SIGKILL):
        p = self.procs.pop("plexstream")
        p.send_signal(sig)
        p.wait(20)

    def stop(self):
        if self.real_plex:
            try_(lambda: self.plex_libraries(make=False))
        for p in self.procs.values():
            p.terminate()
        for p in self.procs.values():
            try:
                p.wait(20)
            except subprocess.TimeoutExpired:
                p.kill()
        subprocess.run(["fusermount3", "-uz", self.path("mount")], stderr=subprocess.DEVNULL)

    # -------------------------------------------------------------- real Plex

    def ask_plex(self, path, method="GET", raw=False, **query):
        url = self.plex + path + ("?" + urllib.parse.urlencode(query) if query else "")
        r = urllib.request.Request(url, method=method, headers={"Accept": "application/json"})
        with urllib.request.urlopen(r, timeout=30) as f:
            body = f.read()
        return body if raw else json.loads(body or b"{}").get("MediaContainer", {})

    def plex_libraries(self, make=True):
        """Libraries of our own on the real server, or remove them."""
        for d in self.ask_plex("/library/sections").get("Directory", []):
            if d["title"].startswith("plexstream e2e"):
                self.ask_plex(f"/library/sections/{d['key']}", "DELETE")
        if make:
            for kind, scanner, agent, folder in (
                ("movie", "Plex Movie", "tv.plex.agents.movie", "Movies"),
                ("show", "Plex TV Series", "tv.plex.agents.series", "TV Shows"),
            ):
                self.ask_plex("/library/sections", "POST", name=f"plexstream e2e {kind}", type=kind, agent=agent,
                              scanner=scanner, language="en-US", location=self.path("library", folder))

    def in_plex(self, kind):
        """What the real server has in our library: [item], with its files."""
        for d in self.ask_plex("/library/sections")["Directory"]:
            if d["title"] == f"plexstream e2e {kind}":
                q = {"type": 4} if kind == "show" else {}
                return self.ask_plex(f"/library/sections/{d['key']}/all", **q).get("Metadata", [])
        return []

    # ------------------------------------------------------ filling the world

    def movie(self, id, name, year=2010, **kw):
        self.world.movies[id] = {"name": name, "date": f"{year}-01-02", "runtime": 1, **kw}

    def release(self, title, files, **ids):
        """Offer a torrent holding `files` ({path in it: footage})."""
        root = self.path("seed", title)
        shutil.rmtree(root, ignore_errors=True)
        # (libtorrent asks web seeds for the wrong path when there is one file.)
        for name, src in (files | {"about.nfo": "test"}).items():
            to = os.path.join(root, name)
            os.makedirs(os.path.dirname(to), exist_ok=True)
            if os.path.exists(src):
                shutil.copy(src, to)
                # Different bytes, or it is the same torrent again.
                with open(to, "ab") as f:
                    f.write(title.encode())
            else:
                open(to, "w").write(src)
        data, info_hash = make_torrent(root, f"{self.net}/files/seed/")
        self.world.nzb_files[f"{title}.torrent"] = data
        r = {"title": title, "link": f"{self.net}/grab/{title}.torrent", "size": 60_000_000, **ids}
        self.world.torrents.append(r)
        return info_hash

    def nzb(self, title, src, broken=False, **ids):
        os.makedirs(self.path("seed"), exist_ok=True)
        path = self.path("seed", f"{title}.mkv")
        shutil.copy(src, path)
        self.world.nzb_files[f"{title}.nzb"] = post_to_usenet(self.world, path, broken)
        self.world.nzbs.append({"title": title, "link": f"{self.net}/grab/{title}.nzb", "size": 50_000_000, **ids})

    def media(self, name):
        return self.path("media", name)

    def online(self, tmdb, src="online.mp4"):
        """Put a movie on the fake streaming server."""
        os.makedirs(self.path("stream"), exist_ok=True)
        to = self.path("stream", f"{tmdb}.mp4")
        if not os.path.exists(to):
            shutil.copy(self.media(src), to)
            with open(to, "ab") as f:
                f.write(b"\0\0\0\x10free" + str(tmdb).encode().rjust(8))
        return to

    def qbittorrent(self, path, **form):
        base = f"http://127.0.0.1:{self.qbt_port}/api/v2"
        o = urllib.request.build_opener(urllib.request.HTTPCookieProcessor())
        o.addheaders = [("Referer", base)]
        o.open(f"{base}/auth/login", b"username=admin&password=torrents").read()
        return o.open(f"{base}/{path}", urllib.parse.urlencode(form).encode() if form else None).read()

    def torrents(self):
        """What qBittorrent has."""
        return {t["hash"]: t for t in json.loads(self.qbittorrent("torrents/info"))}

    def add_torrent(self, title):
        """Add a release to qBittorrent as somebody else would."""
        self.qbittorrent("torrents/add", urls=f"{self.net}/grab/{urllib.parse.quote(title)}.torrent?apikey={INDEXER_KEY}")


# ---------------------------------------------------------------------- checks

PARTS = []


def part(f):
    PARTS.append(f)
    return f


class Test:
    def __init__(self, lab):
        self.lab, self.w = lab, lab.world
        self.nobody = Person(lab.url)
        self.admin = Person(lab.url)
        self.people = {}
        self.checks = 0

    def ok(self, what, cond, detail=""):
        self.checks += 1
        if not cond:
            raise AssertionError(f"{what} {detail}")
        print(f"    ok  {what}")

    def title(self, tmdb, kind="movie", who=None):
        who = who or self.admin
        id = who("GET", f"/media/{kind}/{tmdb}")["library_id"]
        return who("GET", f"/library/{id}") if id else None

    def items(self, tmdb, kind="movie"):
        t = self.title(tmdb, kind)
        return t["items"] if t else []

    def wait_item(self, what, tmdb, cond, seconds=90, kind="movie"):
        # Its scanner reads the streams, and they stay for 5 minutes after that.
        seconds += 400 * self.lab.real_plex
        last = []

        def f():
            last[:] = self.items(tmdb, kind)
            return last if last and all(cond(i) for i in last) else None

        try:
            return until(what, f, seconds)
        except AssertionError as e:
            keys = ("episode", "online", "online_error", "local", "local_stage", "local_error", "progress")
            raise AssertionError(f"{e}\n{json.dumps([{k: i[k] for k in keys} for i in last], indent=1)}") from None

    def request(self, who, tmdb, kind="movie", **kw):
        return who("POST", "/requests", {"kind": kind, "tmdb": tmdb, **kw})

    def is_link(self, item):
        p = item["library_path"]
        return p and os.path.islink(p) and os.path.exists(p)

    def is_file(self, item):
        p = item["library_path"]
        return p and os.path.isfile(p) and not os.path.islink(p)


saved = lambda i: i["local"] == "done"
streams = lambda i: i["online"] == "ready" and i["library_path"]


@part
def accounts(t):
    """First start, sign-in and protection of the API"""
    lab = t.lab
    t.ok("a new server wants to be set up", t.nobody("GET", "/status")["setup"])
    t.nobody.refused(401, "GET", "/me")
    t.nobody.refused(400, "POST", "/setup", {"username": "root", "password": "short"})
    t.admin("POST", "/setup", {"username": "root", "password": "correct horse"})
    t.ok("the first account is an admin", "admin" in t.admin("GET", "/me")["can"])
    t.nobody.refused(409, "POST", "/setup", {"username": "evil", "password": "correct horse"})
    t.nobody.refused(401, "POST", "/login", {"username": "root", "password": "wrong horse"})
    t.admin.refused(403, "POST", "/roles", {"name": "x", "permissions": []}, headers={"Content-Type": "application/json"})
    t.ok("other websites can't act for a signed-in person", True)
    t.admin.refused(422, "POST", "/roles", {"nonsense": 1})
    key = t.admin("GET", "/system")["api_key"]
    t.ok("the API key works", Person(lab.url, key)("GET", "/users")[0]["username"] == "root")
    t.nobody.refused(401, "GET", "/users")
    Person(lab.url, "wrong").refused(401, "GET", "/users")
    html = urllib.request.urlopen(lab.url + "/requests")
    t.ok("the web UI is served on every page", b"js/app.js" in html.read())
    t.ok("with a content security policy", "default-src 'self'" in html.headers["Content-Security-Policy"])


@part
def configure(t):
    """Settings, and tests of each service"""
    a, lab, net = t.admin, t.lab, t.lab.net
    put = lambda s, v: a("PUT", f"/settings/{s}", v)
    test = lambda s, v: a("POST", f"/test/{s}", v)["message"]
    t.w.movies[603] = {"name": "The Matrix", "date": "1999-03-31", "runtime": 136}

    tmdb = {"api_key": TMDB_KEY, "url": f"{net}/tmdb"}
    t.ok("TMDB test", "Matrix" in test("metadata", tmdb))
    a.refused(502, "POST", "/test/metadata", tmdb | {"api_key": "nope"})
    t.ok("secrets are masked", put("metadata", tmdb)["api_key"] == "********")
    t.ok("a masked secret still tests", "Matrix" in test("metadata", tmdb | {"api_key": "********"}))

    ix = lambda **k: {"id": "", "name": "Torrents", "protocol": "torrent", "url": f"{net}/torznab", "api_key": INDEXER_KEY} | k
    t.ok("indexer test", "tmdbid" in test("indexers", ix()))
    t.ok("indexer with a wrong key", "credentials" in a.refused(502, "POST", "/test/indexers", ix(api_key="x")))
    list_ = [ix()]
    if lab.sab:
        list_.append(ix(name="Usenet", protocol="usenet", url=f"{net}/newznab/api"))
    put("indexers", list_)

    qbt = {"id": "", "name": "qBittorrent", "kind": "qbittorrent", "url": f"http://127.0.0.1:{lab.qbt_port}",
           "username": "admin", "password": "torrents"}
    t.ok("qBittorrent test", "qBittorrent v" in until("qBittorrent", lambda: try_(lambda: test("clients", qbt)), 30))
    t.ok("a wrong password shows", "refused" in a.refused(502, "POST", "/test/clients", qbt | {"password": "x"}))
    clients = [qbt]
    if lab.sab:
        sab = {"id": "", "name": "SABnzbd", "kind": "sabnzbd", "url": f"http://127.0.0.1:{lab.sab_port}", "api_key": "sab-key"}
        t.ok("SABnzbd test", "SABnzbd 5" in until("SABnzbd", lambda: try_(lambda: test("clients", sab)), 60))
        t.ok("a wrong API key shows", "API Key" in a.refused(502, "POST", "/test/clients", sab | {"api_key": "x"}))
        clients.append(sab)
    put("clients", clients)
    a.refused(502, "POST", "/test/clients", qbt | {"url": "http://127.0.0.1:9"})

    put("online", {"enabled": True, "providers": [], "use_sources": True, "custom": [
        {"id": "", "name": "home", "movie_url": f"{net}/files/stream/{{tmdb}}.mp4",
         "episode_url": f"{net}/files/stream/{{tmdb}}-{{season}}-{{episode}}/index.m3u8"}]})
    put("downloads", {"remove_after": "import", "min_free_gb": 1})
    put("transcode", {"encoder": lab.args.encoder})
    subs = {"languages": ["en"], "gestdown": {"enabled": False}, "opensubtitles": {
        "enabled": True, "url": f"{net}/opensubtitles", "api_key": SUBS_KEY, "username": "sub", "password": "titles"}}
    test("subtitles-opensubtitles", subs)
    a.refused(502, "POST", "/test/subtitles-opensubtitles", subs | {"opensubtitles": subs["opensubtitles"] | {"password": "x"}})
    put("subtitles", subs)
    hook = {"id": "", "name": "log", "kind": "json", "url": f"{net}/hook"}
    test("notifications", hook)
    t.ok("webhook test arrives", t.w.hooks[-1]["event"] == "test")
    put("notifications", [hook])
    plex = {"url": lab.plex}
    if lab.real_plex:
        lab.plex_libraries()
    t.ok("Plex test", "2 libraries" in test("plex", plex))
    put("plex", plex)
    a.refused(400, "PUT", "/settings/profiles", [])
    a.refused(400, "PUT", "/settings/nope", {})


def try_(f):
    try:
        return f()
    except (Refused, OSError):
        return None


@part
def approval(t):
    """Roles, and a request's way through the approval chain"""
    a = t.admin
    roles = {r["name"]: r["id"] for r in a("GET", "/roles")}
    t.ok("starts with sensible roles", {"Admin", "Manager", "Trusted", "Member"} <= set(roles))
    roles["Parent"] = a("POST", "/roles", {"name": "Parent", "permissions": ["request_movies"]})["id"]
    for name, role in [("kid", "Member"), ("mum", "Parent"), ("boss", "Manager"), ("friend", "Trusted")]:
        a("POST", "/users", {"username": name, "password": f"{name} password", "role_id": roles[role]})
        t.people[name] = Person(t.lab.url)
        t.people[name]("POST", "/login", {"username": name, "password": f"{name} password"})
    kid, mum, boss, friend = (t.people[n] for n in ("kid", "mum", "boss", "friend"))
    a("PUT", "/settings/requests", {"default_storage": "online", "approval_chain": [roles["Parent"], roles["Manager"]]})

    for who, path in [(kid, "/users"), (kid, "/settings"), (kid, "/queue"), (boss, "/settings"), (boss, "/users"), (kid, "/system")]:
        who.refused(403, "GET", path)
    t.ok("people only see what their role allows", True)

    t.lab.movie(1, "First Film")
    t.lab.online(1)
    found = kid("GET", "/search?q=first")["results"]
    t.ok("search finds it", [c["name"] for c in found] == ["First Film"] and found[0]["state"] is None)
    kid.refused(403, "POST", "/requests", {"kind": "movie", "tmdb": 1, "storage": "local"})
    r = t.request(kid, 1)
    t.ok("the request waits", r["status"] == "pending")
    kid.refused(409, "POST", "/requests", {"kind": "movie", "tmdb": 1})
    t.people["kid"].refused(404, "GET", "/media/movie/999999")
    t.ok("the search shows it", kid("GET", "/search?q=first")["results"][0]["state"] == "requested")
    kid.refused(403, "POST", f"/requests/{r['id']}/approve", {})
    boss.refused(403, "POST", f"/requests/{r['id']}/approve", {})
    t.ok("not everyone may approve, nor out of turn", True)
    t.ok("nothing is added yet", t.title(1) is None)
    t.ok("others' requests are private", friend("GET", "/requests")["requests"] == [])

    seen = mum("GET", "/requests")["requests"][0]
    t.ok("the first approver sees it", seen["may_decide"] and seen["waiting_for"] == "Parent" and seen["user"] == "kid")
    r = mum("POST", f"/requests/{r['id']}/approve", {"note": "after homework"})
    t.ok("one approval isn't enough", r["status"] == "pending" and r["step"] == 1)
    mum.refused(403, "POST", f"/requests/{r['id']}/approve", {})
    r = boss("POST", f"/requests/{r['id']}/approve", {})
    t.ok("the second settles it", r["status"] == "approved")
    boss.refused(409, "POST", f"/requests/{r['id']}/deny", {})
    until("webhooks", lambda: {"request_pending", "request_approved"} <= {h["event"] for h in t.w.hooks}, 10)

    t.lab.movie(2, "Second Film")
    r = t.request(kid, 2)
    r = mum("POST", f"/requests/{r['id']}/deny", {"note": "too scary"})
    t.ok("a request can be denied", r["status"] == "denied")
    mine = [x for x in kid("GET", "/requests")["requests"] if x["tmdb"] == 2][0]
    t.ok("with a reason", mine["approvals"][0]["note"] == "too scary")
    r = t.request(kid, 2)
    kid("DELETE", f"/requests/{r['id']}")
    t.ok("and withdrawn", all(x["status"] != "pending" for x in kid("GET", "/requests")["requests"]))


@part
def rules(t):
    """What the approval chain and the limits stand up to"""
    a, kid, mum, boss = t.admin, *(t.people[n] for n in ("kid", "mum", "boss"))
    roles = {r["name"]: r["id"] for r in a("GET", "/roles")}
    chain = lambda *names: a("PUT", "/settings/requests", {"default_storage": "online", "approval_chain": [roles[n] for n in names]})
    pending = lambda id: [r for r in a("GET", "/requests")["requests"] if r["id"] == id][0]
    for id in (4, 5, 6):
        t.lab.movie(id, f"Rules {id}")

    can = ["manage_users", "approve_requests", "request_movies", "request_tv"]
    roles["Helper"] = a("POST", "/roles", {"name": "Helper", "permissions": can})["id"]
    helper = a("POST", "/users", {"username": "helper", "password": "helper password", "role_id": roles["Helper"]})["id"]
    h = Person(t.lab.url)
    h("POST", "/login", {"username": "helper", "password": "helper password"})
    new = {"username": "sock", "password": "sock password"}
    h.refused(403, "POST", "/users", new | {"role_id": roles["Parent"]})
    mum_id = [u for u in h("GET", "/users") if u["username"] == "mum"][0]["id"]
    h.refused(403, "PATCH", f"/users/{mum_id}", {"password": "taken over"})
    sock = h("POST", "/users", new | {"role_id": roles["Member"]})["id"]
    h.refused(403, "PATCH", f"/users/{sock}", {"role_id": roles["Parent"]})
    t.ok("whoever adds people can't make approvers", True)
    a.refused(409, "PATCH", f"/users/{sock}", {"email": "new@example.com", "username": "kid"})
    t.ok("a refused change changes nothing", [u["email"] for u in a("GET", "/users") if u["id"] == sock] == [None])
    a("DELETE", f"/users/{sock}")

    r = t.request(mum, 5)
    t.ok("nobody approves their own request", not mum("GET", "/requests")["requests"][0]["may_decide"])
    mum.refused(403, "POST", f"/requests/{r['id']}/approve", {})
    mum("DELETE", f"/requests/{r['id']}")

    r = t.request(kid, 4)
    mum("POST", f"/requests/{r['id']}/approve", {})
    a.refused(409, "DELETE", f"/roles/{roles['Parent']}")
    chain("Helper", "Parent")
    t.ok("a new chain starts from the beginning", (p := pending(r["id"]))["step"] == 0 and p["waiting_for"] == "Helper", p)
    chain("Parent", "Manager")
    kid("DELETE", f"/requests/{r['id']}")

    def attempt(_):
        try:
            return t.request(kid, 6)["id"]
        except Refused as e:
            return e.status
    with ThreadPoolExecutor(8) as pool:
        got = sorted(pool.map(attempt, range(8)))
    t.ok("asking eight times at once is one request", got[1:] == [409] * 7, got)
    # Approved and denied at the same moment: one of them wins.
    who = [(a, "approve"), (a, "deny")] * 4

    def decide(x):
        try:
            return x[0]("POST", f"/requests/{got[0]}/{x[1]}", {})["status"]
        except Refused as e:
            return e.status
    with ThreadPoolExecutor(8) as pool:
        said = [s for s in pool.map(decide, who) if s != 409]
    t.ok("only one decision counts", len(said) == 1 and pending(got[0])["status"] == said[0] and (t.title(6) is None) == (said[0] == "denied"), said)

    with ThreadPoolExecutor(30) as pool:
        tried = 0
        def one(_):
            nonlocal tried
            try:
                Person(t.lab.url)("POST", "/login", {"username": "helper", "password": "wrong password"})
            except Refused as e:
                tried += e.status == 401
        list(pool.map(one, range(30)))
    t.ok("guessing in parallel doesn't get more guesses", 0 < tried <= 10, tried)
    a("DELETE", f"/users/{helper}")
    a("DELETE", f"/roles/{roles['Helper']}")


@part
def online(t):
    """An approved title can be streamed, and stays online only"""
    [i] = t.wait_item("the stream", 1, streams, 30)
    t.ok("it is a link in the library", t.is_link(i), i["library_path"])
    t.ok("named for Plex", i["library_path"].endswith("Movies/First Film (2010) {tmdb-1}/First Film (2010).mp4"))
    t.ok("with the bytes of the stream", open(i["library_path"], "rb").read() == open(t.lab.online(1), "rb").read())
    with open(i["library_path"], "rb") as f:
        f.seek(1_000_003)
        got = f.read(777)
    t.ok("seeking works", got == open(t.lab.online(1), "rb").read()[1_000_003 : 1_000_003 + 777])
    t.ok("nothing is downloaded", i["local"] == "none" and not t.lab.torrents())
    t.ok("people see it is there", t.people["kid"]("GET", "/search?q=first")["results"][0]["state"] == "available")
    t.people["kid"].refused(409, "POST", "/requests", {"kind": "movie", "tmdb": 1})
    if not t.lab.real_plex:
        until("Plex to be told", lambda: t.w.requests("/plex/library/sections/1/refresh"), 20)
    until("the webhook", lambda: "online" in {h["event"] for h in t.w.hooks}, 10)

    t.lab.movie(3, "Listed Film", 2005)
    t.request(t.people["friend"], 3)
    [i] = t.wait_item("the stream", 3, streams, 30)
    t.ok("titles are found in the configured sources too", open(i["library_path"], "rb").read(100_000) == open(t.lab.media("online2.mp4"), "rb").read(100_000))


@part
def local(t):
    """Streamed at first, then downloaded, converted, subtitled and swapped in"""
    lab = t.lab
    lab.movie(10, "Local Film", imdb="tt0000010")
    lab.online(10)
    # The best looking one is a fake.
    fake = lab.release("Local.Film.2010.1080p.BluRay.REMUX.AVC-FAKE", {"Local.Film.2010.mkv": lab.media("trailer.mkv")}, tmdb=10, seeders=500)
    good = lab.release("Local.Film.2010.1080p.WEB-DL.x265-GOOD", {"Local.Film.2010.1080p.mkv": lab.media("film.mkv"), "Sample/sample.mkv": lab.media("trailer.mkv")}, tmdb=10, seeders=50)
    lab.release("Local.Film.2010.HDCAM.x264-BAD", {"cam.mkv": lab.media("film.mkv")}, tmdb=10, seeders=5000)
    lab.release("Other.Film.2010.1080p.BluRay-X", {"o.mkv": lab.media("film.mkv")}, tmdb=10, seeders=5000)
    r = t.request(t.people["friend"], 10, storage="local")
    t.ok("approved automatically by role", r["status"] == "approved")
    [i] = t.wait_item("the stream first", 10, lambda i: streams(i) or saved(i), 30)
    t.ok("it can be streamed meanwhile", t.is_link(i) or t.is_file(i))
    [i] = t.wait_item("the local file", 10, saved, 240)
    t.ok("the link became a file", t.is_file(i), i["library_path"])
    t.ok("the stream is gone from the mount", i["online"] == "retired" and not [f for f in glob.glob(lab.path("mount/managed/*/*")) if f.split("/")[-2] == str(i["id"])])
    p = probe(i["library_path"])
    codecs = [(s["codec_type"], s["codec_name"]) for s in p["streams"]]
    t.ok("converted to what plays everywhere", codecs[:3] == [("video", "h264"), ("audio", "aac"), ("audio", "ac3")], codecs)
    v = p["streams"][0]
    t.ok("in 8 bit, full size and full length", v["pix_fmt"] == "yuv420p" and v["height"] == 1080 and float(p["format"]["duration"]) > 44)
    head = open(i["library_path"], "rb").read(1 << 20)
    t.ok("ready to stream (index first)", b"moov" in head)
    size = os.path.getsize(i["library_path"])
    t.ok("smaller than the download", size < os.path.getsize(lab.media("film.mkv")), f"{size}")
    [sub] = i["subs"]
    t.ok("subtitles are next to it", sub["source"] == "embedded" and "Line 3 of the embedded" in open(sub["path"]).read() and sub["path"].endswith("Local Film (2010).en.srt"))
    title = t.title(10)
    t.ok("the fake is on the blocklist", [b["release"] for b in title["blocklist"]] == ["Local.Film.2010.1080p.BluRay.REMUX.AVC-FAKE"])
    until("the torrents to be removed", lambda: not {fake, good} & set(lab.torrents()), 30)
    t.ok("and their files", not os.path.exists(lab.path("dl/torrents/Local.Film.2010.1080p.WEB-DL.x265-GOOD")))
    until("the webhook", lambda: "local" in {h["event"] for h in t.w.hooks}, 10)


@part
def series(t):
    """A show: season pack, missing episodes, new episodes"""
    lab = t.lab
    names = ["One", "Two", "Three", "Four"]
    t.w.shows[20] = {"name": "Test Show", "date": "2015-05-01", "runtime": 1, "tvdb": 777, "status": "Returning Series",
                     "seasons": {1: [(n, x, f"2015-05-0{n}") for n, x in enumerate(names, 1)], 2: [(1, "Later", "2016-01-01")]}}
    for e in range(1, 5):
        os.makedirs(lab.path(f"stream/20-1-{e}"), exist_ok=True)
        for f in glob.glob(lab.media("hls/*")):
            shutil.copy(f, lab.path(f"stream/20-1-{e}"))
        t.w.subtitles[(20, 1, e)] = srt(f"episode {e}")
    ep = lab.media("episode.mkv")
    lab.release("Test.Show.S01.1080p.WEB-DL.x265-PACK", {f"Test.Show.S01E0{n}.mkv": ep for n in (1, 2)} | {
        "Test.Show.S01E03.mkv": ep, "Test.Show.S01E03.en.srt": srt("release")}, tvdb=777, size=200_000_000)
    lab.release("Test.Show.S01E04.720p.WEB-DL.x265-ONE", {"obfuscated.mkv": ep}, tvdb=777)
    t.request(t.people["friend"], 20, "tv", seasons=[1], storage="local")
    got = t.wait_item("all episodes", 20, saved, 300, "tv")
    t.ok("only the requested season", {(i["season"], i["episode"]) for i in got} == {(1, n) for n in range(1, 5)})
    t.ok("named for Plex", got[0]["library_path"].endswith("TV Shows/Test Show (2015) {tmdb-20}/Season 01/Test Show (2015) - s01e01.mp4"))
    t.ok("subtitles from the pack", [s["source"] for s in got[2]["subs"]] == ["release"], got[2]["subs"])
    t.ok("subtitles from a provider", [s["source"] for s in got[0]["subs"]] == ["opensubtitles"] and "episode 1" in open(got[0]["subs"][0]["path"]).read())

    # A fifth episode airs.
    t.w.shows[20]["seasons"][1].append((5, "Five", "2015-05-05"))
    lab.release("Test.Show.S01E05.1080p.WEB-DL.x265-NEW", {"Test.Show.S01E05.mkv": ep}, tvdb=777)
    id = t.title(20, "tv")["id"]
    t.admin("POST", f"/library/{id}/refresh", {})
    got = t.wait_item("the new episode", 20, saved, 120, "tv")
    t.ok("new episodes come by themselves", len(got) == 5)

    r = t.request(t.people["kid"], 20, "tv", seasons=[2])
    t.people["kid"].refused(409, "POST", "/requests", {"kind": "tv", "tmdb": 20, "seasons": [1]})
    r = t.admin("POST", f"/requests/{r['id']}/approve", {})
    t.ok("an admin's approval skips the chain", r["status"] == "approved")
    i = until("season 2", lambda: [i for i in t.items(20, "tv") if i["season"] == 2 and i["online_error"]], 30)[0]
    t.ok("a missing stream is explained", "home" in i["online_error"] and i["local"] == "none", i["online_error"])


@part
def real_plex(t):
    """What a real Plex server makes of it (Big Buck Bunny, so that it knows it)"""
    lab = t.lab
    if not lab.real_plex:
        print("    skipped: PLEX isn't set")
        return
    lab.movie(10378, "Big Buck Bunny", 2008, imdb="tt1254207")
    lab.online(10378)
    t.request(t.people["friend"], 10378)
    [i] = t.wait_item("the stream", 10378, streams, 60)

    def bunny():
        for m in lab.in_plex("movie"):
            files = [p for v in m["Media"] for p in v["Part"]]
            if m["title"] == "Big Buck Bunny" and [p["file"] for p in files] == [i["library_path"]] and files[0].get("size") == os.path.getsize(i["library_path"]):
                return m
    m = until("Plex to find the stream by itself", lambda: bunny(), 120, 1)
    t.ok("Plex knows which movie it is", m["guid"].startswith("plex://movie/"), m["guid"])
    part = m["Media"][0]["Part"][0]
    t.ok("Plex streams it", lab.ask_plex(part["key"], raw=True) == open(lab.online(10378), "rb").read())

    # While Plex still fetches a new item's metadata, it forgets such marks.
    def watched():
        lab.ask_plex("/:/scrobble", raw=True, key=m["ratingKey"], identifier="com.plexapp.plugins.library")
        time.sleep(4)
        return bunny().get("viewCount")
    views = until("Plex to mark it as watched", watched, 60)

    lab.release("Big.Buck.Bunny.2008.1080p.BluRay.x265-FREE", {"bbb.mkv": lab.media("film.mkv")}, tmdb=10378)
    t.people["friend"]("POST", f"/library/{t.title(10378)['id']}/storage", {"storage": "local"})
    seen = []

    def swapped(i):
        now = [(m["ratingKey"], m.get("viewCount")) for m in lab.in_plex("movie") if m["title"] == "Big Buck Bunny"]
        if not seen or seen[-1] != now:
            seen.append(now)
        return saved(i)
    [i] = t.wait_item("the local file", 10378, swapped, 600)
    n = until("Plex to see the file", lambda: bunny(), 120, 1)
    t.ok("the file took the stream's place", n["ratingKey"] == m["ratingKey"] and t.is_file(i))
    t.ok("without ever being gone", {len(s) for s in seen} == {1}, seen)
    t.ok("what was watched stays watched", n.get("viewCount") == views, (views, seen))
    full = lab.ask_plex(f"/library/metadata/{n['ratingKey']}", checkFiles=1)["Metadata"][0]
    [media] = full["Media"]
    kinds = [(s["streamType"], s.get("codec"), s.get("languageCode")) for s in media["Part"][0]["Stream"]]
    t.ok("Plex sees the converted tracks and the subtitles", [k[:2] for k in kinds[:3]] == [(1, "h264"), (2, "aac"), (2, "ac3")] and (3, "srt", "eng") in kinds, kinds)
    t.ok("and can stream it as it is", media.get("optimizedForStreaming") in (1, True) and media["container"] == "mp4", media)
    if t.title(20, "tv"):
        episodes = until("the show in Plex", lambda: (e := lab.in_plex("show")) and len(e) >= 5 and e, 60, 1)
        t.ok("episodes are where they belong", {(e["parentIndex"], e["index"]) for e in episodes} == {(1, n) for n in range(1, 6)})


@part
def usenet(t):
    """Usenet through SABnzbd, with a broken post first"""
    lab = t.lab
    if not lab.sab:
        print("    skipped: SABNZBD isn't set")
        return
    lab.movie(30, "Usenet Film")
    t.w.subtitles[(30, 0, 0)] = srt("provider's")
    lab.nzb("Usenet.Film.2010.1080p.BluRay.x265-GONE", lab.media("episode.mkv"), broken=True, tmdb=30)
    lab.nzb("Usenet.Film.2010.720p.WEB-DL.x265-GOOD", lab.media("episode.mkv"), tmdb=30)
    t.request(t.people["friend"], 30, storage="local")
    [i] = t.wait_item("the local file", 30, saved, 240)
    t.ok("saved from Usenet", t.is_file(i))
    t.ok("the broken post is on the blocklist", [b["release"] for b in t.title(30)["blocklist"]] == ["Usenet.Film.2010.1080p.BluRay.x265-GONE"])
    until("SABnzbd's files to be removed", lambda: not glob.glob(lab.path("dl/usenet/done/plexstream/*")), 30)


@part
def from_stream(t):
    """No release anywhere: the online stream is saved instead"""
    lab = t.lab
    lab.movie(40, "Rare Film")
    lab.online(40)
    t.request(t.people["friend"], 40, storage="local")
    [i] = t.wait_item("the local file", 40, saved, 120)
    t.ok("the stream was saved", t.is_file(i))
    src, out = probe(lab.online(40)), probe(i["library_path"])
    t.ok("video that is fine isn't re-encoded", src["streams"][0]["nb_frames"] == out["streams"][0]["nb_frames"]
         and abs(int(src["streams"][0]["bit_rate"]) - int(out["streams"][0]["bit_rate"])) < 2000)
    t.ok("nothing is left in the work folder", not glob.glob(lab.path("tmp/online/*")) and not glob.glob(lab.path("tmp/convert/*")))


@part
def switching(t):
    """Changing one's mind between online only and local"""
    friend, kid = t.people["friend"], t.people["kid"]
    title = t.title(40)
    [i] = title["items"]
    path = f"/library/{title['id']}/storage"
    kid.refused(403, "POST", path, {"storage": "online"})
    friend("POST", path, {"storage": "online"})
    [i] = t.wait_item("the link", 40, lambda i: streams(i) and i["local"] == "none", 60)
    until("the link in the library", lambda: t.is_link(t.items(40)[0]), 20)
    t.ok("the file became a link again", not i["local_media"])
    friend("POST", path, {"storage": "local"})
    [i] = t.wait_item("the file", 40, saved, 120)
    t.ok("and a file again", t.is_file(i))
    t.people["boss"].refused(404, "POST", "/library/9999/storage", {"storage": "local"})
    # Someone else's title: only managers may.
    friend.refused(403, "POST", f"/library/{t.title(1)['id']}/storage", {"storage": "local"})
    [i] = t.items(1)
    with open(i["library_path"], "rb") as f:  # Somebody watches.
        f.read(1000)
        t.people["boss"]("POST", f"/library/{t.title(1)['id']}/storage", {"storage": "local"})
        [i] = t.wait_item("it to wait for viewers", 1, lambda i: "watches" in (i["local_stage"] or ""), 60)
        t.ok("a stream isn't replaced while it is watched", t.is_link(i) and f.read(1000))
    # That lasts for minutes after the last read; `crashes` sees the end of it.


@part
def by_hand(t):
    """Picking a release by hand, and cancelling a download"""
    lab, boss = t.lab, t.people["boss"]
    title = t.title(10)
    r = boss("GET", f"/library/{title['id']}/releases?item={title['items'][0]['id']}")
    names = {x["title"]: x for x in r["releases"]}
    t.ok("unfit releases are explained", names["Local.Film.2010.HDCAM.x264-BAD"]["rejected"] and "Other.Film.2010.1080p.BluRay-X" not in names, list(names))
    t.ok("indexer keys stay on the server", INDEXER_KEY not in json.dumps(r) and "link" not in r["releases"][0])
    before = os.stat(title["items"][0]["library_path"]).st_ino
    boss("POST", f"/library/{title['id']}/grab", {"search": r["search"], "n": names["Local.Film.2010.HDCAM.x264-BAD"]["n"]})
    [i] = t.items(10)
    t.ok("the old file stays until then", i["local"] != "done" and t.is_file(i), i["local"])
    [i] = t.wait_item("the new file", 10, saved, 180)
    t.ok("then it is replaced", os.stat(i["library_path"]).st_ino != before and t.is_file(i))

    lab.movie(50, "Slow Film")
    h = lab.release("Slow.Film.2010.1080p.WEB-DL.x265-A", {"a.mkv": lab.media("film.mkv")}, tmdb=50)
    t.w.slow = 100_000
    t.request(boss, 50, storage="local")
    [i] = t.wait_item("the download", 50, lambda i: i["local"] == "downloading", 30)
    act = boss("GET", "/queue")
    [d] = [d for d in act["downloads"] if d["title"]["label"] == "Slow Film (2010)"]
    until("qBittorrent to have it", lambda: h in lab.torrents(), 20)
    boss("DELETE", f"/downloads/{d['id']}?block=true")
    t.w.slow = 0
    until("the torrent to be gone", lambda: h not in lab.torrents(), 20)
    t.ok("cancelled downloads are blocked", [b["reason"] for b in t.title(50)["blocklist"]] == ["cancelled by hand"])
    until("the search to find nothing", lambda: [i for i in t.items(50) if i["local"] == "wanted" and "acceptable" in (i["local_error"] or "") or i["local_error"] and "waiting" in i["local_error"]], 60)
    boss("DELETE", f"/library/{t.title(50)['id']}/blocklist")
    boss("POST", f"/library/{t.title(50)['id']}/retry", {})
    [i] = t.wait_item("the file after all", 50, saved, 180)
    t.ok("until they are allowed again", t.is_file(i))


@part
def crashes(t):
    """The program is killed during a download and a conversion"""
    lab = t.lab
    lab.movie(60, "Crash Film")
    lab.release("Crash.Film.2010.1080p.WEB-DL.x265-A", {"a.mkv": lab.media("film.mkv")}, tmdb=60)
    t.w.slow = 1_000_000
    t.request(t.admin, 60, storage="local")
    t.wait_item("the download", 60, lambda i: i["local"] == "downloading" and i["progress"] > 0, 60)
    lab.kill_plexstream()
    time.sleep(1)
    t.w.slow = 0
    lab.start_plexstream()
    t.ok("sessions survive a restart", t.admin("GET", "/me")["username"] == "root")
    first = t.items(10)[0]
    t.ok("saved titles do, too", saved(first) and t.is_file(first))
    [i] = t.wait_item("the file of the title that was watched", 1, saved, 120)
    t.ok("nobody watches after a restart", t.is_file(i))
    until("the conversion", lambda: t.items(60)[0]["local"] in ("processing", "done"), 120, 0.05)
    lab.kill_plexstream()
    lab.start_plexstream()
    [i] = t.wait_item("the file", 60, saved, 180)
    t.ok("the download and conversion are finished after restarts", t.is_file(i) and float(probe(i["library_path"])["format"]["duration"]) > 44)
    t.ok("streams are mounted again", t.is_link(t.items(3)[0]) and open(t.items(3)[0]["library_path"], "rb").read(1000))


@part
def trouble(t):
    """Things that break: indexers, streams, clients"""
    lab = t.lab
    lab.movie(70, "Broken Film")
    t.w.broken.add("/torznab")
    lab.release("Broken.Film.2010.1080p.WEB-DL.x265-A", {"a.mkv": lab.media("film.mkv")}, tmdb=70)
    t.request(t.admin, 70, storage="local")
    [i] = t.wait_item("the errors", 70, lambda i: i["local_error"] and i["online_error"], 60)
    t.ok("errors are shown", "HTTP 500" in i["local_error"], i["local_error"])
    t.ok("without secrets", INDEXER_KEY not in json.dumps(i) + i["local_error"])
    seen = t.people["kid"]("GET", f"/library/{t.title(70)['id']}")["items"][0]
    t.ok("but not to everyone", seen["local_error"] is None)
    t.w.broken.clear()
    lab.online(70)
    t.admin("POST", f"/library/{t.title(70)['id']}/retry", {})
    [i] = t.wait_item("both", 70, lambda i: saved(i), 180)
    t.ok("trying again works", t.is_file(i))

    # A stream that dies is replaced by another one.
    lab.movie(71, "Moving Film")
    path = lab.online(71)
    t.request(t.admin, 71)
    [i] = t.wait_item("the stream", 71, streams, 30)
    os.rename(path, path + ".gone")
    try:
        with open(i["library_path"], "rb") as f:
            f.seek(-1000, 2)
            f.read()
        t.ok("a dead stream fails", False)
    except OSError:
        t.ok("a dead stream is an error, not a hang", True)
    t.wait_item("the loss to be noticed", 71, lambda i: i["online_error"], 60)
    os.rename(path + ".gone", path)
    t.admin("POST", f"/library/{t.title(71)['id']}/retry", {})


@part
def quotas(t):
    """Request limits"""
    a = t.admin
    role = a("POST", "/roles", {"name": "Limited", "permissions": ["request_movies", "request_tv"], "movie_quota": 2, "season_quota": 1, "quota_days": 7})["id"]
    a("POST", "/users", {"username": "lim", "password": "lim password", "role_id": role})
    lim = Person(t.lab.url)
    lim("POST", "/login", {"username": "lim", "password": "lim password"})
    for id in (80, 81, 82):
        t.lab.movie(id, f"Quota {id}")
    t.request(lim, 80), t.request(lim, 81)
    t.ok("the limit holds", "limit is 2" in lim.refused(403, "POST", "/requests", {"kind": "movie", "tmdb": 82}))
    t.w.shows[83] = {"name": "Quota Show", "date": "2015-05-01", "runtime": 1, "seasons": {1: [(1, "a", "2015-01-01")], 2: [(1, "a", "2015-01-01")]}}
    lim.refused(403, "POST", "/requests", {"kind": "tv", "tmdb": 83})
    t.request(lim, 83, "tv", seasons=[2])
    lim.refused(400, "POST", "/requests", {"kind": "tv", "tmdb": 83, "seasons": [9]})
    # Disabling an account ends its sessions.
    id = [u for u in a("GET", "/users") if u["username"] == "lim"][0]["id"]
    a("PATCH", f"/users/{id}", {"disabled": True})
    lim.refused(401, "GET", "/me")
    lim.refused(403, "POST", "/login", {"username": "lim", "password": "lim password"})
    a("DELETE", f"/users/{id}")
    t.ok("disabled people are out", True)
    a.refused(400, "DELETE", "/users/1")


@part
def plex_accounts(t):
    """Signing in with Plex"""
    a, w = t.admin, t.w
    lab = t.lab
    if not lab.real_plex:
        w.plex_server = "machine-1"
    else:
        req = urllib.request.Request(lab.plex + "/identity", headers={"Accept": "application/json"})
        w.plex_server = json.load(urllib.request.urlopen(req))["MediaContainer"]["machineIdentifier"]
    w.plex_users = {
        "tok-ann": {"id": 11, "username": "ann", "email": "ann@example.com", "shared": True},
        "tok-eve": {"id": 12, "username": "eve", "shared": False},
    }
    visitor = Person(lab.url)
    visitor.refused(403, "POST", "/plex/start", {})
    a("PUT", "/settings/plex", {"url": lab.plex, "sign_in": True})
    s = visitor("POST", "/plex/start", {})
    t.ok("leads to Plex's page", s["url"].startswith("https://app.plex.tv/auth#?") and "code=code1" in s["url"])
    t.ok("waits", visitor("POST", "/plex/check", {"state": s["state"]})["waiting"])
    w.pins[1] = "tok-ann"
    visitor("POST", "/plex/check", {"state": s["state"]})
    me = visitor("GET", "/me")
    t.ok("creates an account with the lowest role", me["username"] == "ann" and me["plex"] and me["role"]["name"] in ("Parent", "Limited"), me["role"]["name"])
    eve = Person(lab.url)
    s = eve("POST", "/plex/start", {})
    w.pins[2] = "tok-eve"
    eve.refused(403, "POST", "/plex/check", {"state": s["state"]})
    t.ok("people without access to the server stay out", True)


@part
def adopting(t):
    """Files that are in the library folder already"""
    lab = t.lab
    lab.movie(90, "Old Film", 1999)
    lab.movie(91, "Older Film", 1990)
    t.w.shows[92] = {"name": "Old Show", "date": "2001-01-01", "runtime": 1, "seasons": {1: [(1, "a", "2001-01-01"), (2, "b", "2001-01-02")]}}
    lib = lab.path("library")
    for d in ("Movies/Old Film (1999)", "Movies/whatever {tmdb-91}", "TV Shows/Old Show (2001)/Season 1", "Movies/Unheard Of (1950)"):
        os.makedirs(f"{lib}/{d}")
    film = f"{lib}/Movies/Old Film (1999)/Old Film (1999).mkv"
    shutil.copy(lab.media("film.mkv"), film)
    open(f"{lib}/Movies/Old Film (1999)/Old Film (1999).en.srt", "w").write(srt("old"))
    shutil.copy(lab.media("episode.mkv"), f"{lib}/Movies/whatever {{tmdb-91}}/x.mkv")
    shutil.copy(lab.media("episode.mkv"), f"{lib}/TV Shows/Old Show (2001)/Season 1/Old Show S01E02.mkv")
    shutil.copy(lab.media("episode.mkv"), f"{lib}/Movies/Unheard Of (1950)/x.mkv")
    t.admin("POST", "/adopt", {})
    e = until("the result", lambda: [e for e in t.admin("GET", "/history") if e["kind"] == "adopted"], 60)[0]
    t.ok("files are taken in", "took in 3 files" in e["message"] and "Unheard Of" in e["message"], e["message"])
    [i] = t.items(90)
    t.ok("as they are", i["library_path"] == film and saved(i) and i["subs"][0]["lang"] == "en")
    t.ok("without wanting what isn't there", [i["episode"] for i in t.items(92, "tv")] == [2])
    t.admin("POST", f"/library/{t.title(90)['id']}/convert", {})
    [i] = t.wait_item("the conversion", 90, lambda i: saved(i) and i["library_path"].endswith(".mp4"), 120)
    t.ok("and converted on request", t.is_file(i) and not os.path.exists(film))
    t.ok("keeping the subtitles", "Line 1" in open(i["subs"][0]["path"]).read())


@part
def safety(t):
    """What isn't ours is left alone"""
    lab, friend, boss = t.lab, t.people["friend"], t.people["boss"]
    data = lambda p: open(p, "rb").read()

    # A file right where a title of ours would go.
    lab.movie(100, "Kept Film")
    lab.online(100)
    folder = lab.path("library/Movies/Kept Film (2010) {tmdb-100}")
    mine = f"{folder}/Kept Film (2010).mp4"
    os.makedirs(folder)
    shutil.copy(lab.media("online2.mp4"), mine)
    open(f"{folder}/Kept Film (2010).en.srt", "w").write(srt("my own"))
    open(f"{folder}/Kept Film (2010).de.commentary.srt", "w").write(srt("my other"))
    lab.release("Kept.Film.2010.1080p.WEB-DL.x265-A", {"a.mkv": lab.media("film.mkv")}, tmdb=100)
    t.request(friend, 100, storage="local")
    [i] = t.wait_item("both to be refused", 100, lambda i: "already is a file" in (i["online_error"] or "") and "already is a file" in (i["local_error"] or ""), 120)
    t.ok("somebody's file isn't overwritten", t.is_file({"library_path": mine}) and data(mine) == data(lab.media("online2.mp4")))
    t.ok("nor shown as ours", not i["playable"] and not i["library_path"])
    n = len([e for e in t.admin("GET", "/history") if e["kind"] == "adopted"])
    t.admin("POST", "/adopt", {})
    until("the result", lambda: len([e for e in t.admin("GET", "/history") if e["kind"] == "adopted"]) > n, 60)
    [i] = t.items(100)
    t.ok("it can be taken in", saved(i) and i["library_path"] == mine and data(mine) == data(lab.media("online2.mp4")), i["local"])
    boss("POST", f"/library/{t.title(100)['id']}/convert", {})
    [i] = t.wait_item("the conversion", 100, saved, 120)
    subs = {os.path.basename(s["path"]): data(s["path"]).decode() for s in i["subs"]}
    t.ok("converting keeps one's own subtitles", "my own" in subs["Kept Film (2010).en.srt"] and "my other" in subs["Kept Film (2010).de.commentary.srt"], list(subs))

    # Two episodes in one file.
    double = lab.path("tmp/double.mkv")
    ffmpeg("-stream_loop", 1, "-i", lab.media("episode.mkv"), "-c", "copy", double)
    t.w.shows[101] = {"name": "Double Show", "date": "2015-05-01", "runtime": 1, "tvdb": 1010, "seasons": {
        1: [(1, "a", "2015-05-01"), (2, "b", "2015-05-02")], 2: [(1, "c", "2015-05-03")]}}
    for e in (1, 2):
        shutil.copytree(lab.media("hls"), lab.path(f"stream/101-1-{e}"))
    lab.release("Double.Show.S01E01E02.1080p.WEB-DL.x265-TWO", {"Double.Show.S01E01E02.mkv": double}, tvdb=1010)
    t.request(friend, 101, "tv", seasons=[1], storage="local")
    a, b = t.wait_item("the double episode", 101, saved, 180, "tv")
    both = a["library_path"]
    t.ok("one file for both", both == b["library_path"] and both.endswith("Double Show (2015) - s01e01-e02.mp4"), both)
    path = f"/library/{t.title(101, 'tv')['id']}"
    t.ok("converting one converts the file", boss("POST", f"{path}/convert", {"items": [a["id"]]})["queued"] == 2)
    a, b = t.wait_item("the conversion", 101, saved, 120, "tv")
    t.ok("which stays theirs", a["library_path"] == b["library_path"] == both and float(probe(both)["format"]["duration"]) > 88)
    friend("POST", f"{path}/storage", {"storage": "online", "items": [a["id"]]})
    until("the first to be a link", lambda: t.is_link(t.items(101, "tv")[0]), 60)
    b = t.items(101, "tv")[1]
    t.ok("the other one keeps the file", t.is_file(b) and b["library_path"] == both)
    friend("POST", f"{path}/storage", {"storage": "online", "items": [b["id"]]})
    until("the second to be a link", lambda: t.is_link(t.items(101, "tv")[1]), 60)
    t.ok("until nobody needs it", not os.path.exists(both))

    r = t.request(t.people["kid"], 101, "tv", seasons=[2])
    t.admin("POST", f"/requests/{r['id']}/approve", {})
    friend.refused(403, "POST", f"{path}/storage", {"storage": "local", "seasons": [2]})
    seen = {i["season"]: i["may_choose_storage"] for i in friend("GET", path)["items"]}
    t.ok("one only chooses for what one requested", seen == {1: True, 2: False}, seen)

    # TMDB corrects a name.
    lab.movie(102, "Mispelled Film")
    lab.online(102)
    t.request(friend, 102)
    [i] = t.wait_item("the stream", 102, streams, 30)
    lab.movie(102, "Misspelled Film")
    boss("POST", f"/library/{t.title(102)['id']}/refresh", {})
    t.ok("a new name doesn't break the link", t.title(102)["name"] == "Misspelled Film" and data(i["library_path"]) == data(lab.online(102)))

    # Somebody has the torrent already.
    lab.movie(103, "Shared Film")
    name = "Shared.Film.2010.1080p.WEB-DL.x265-A"
    h = lab.release(name, {"Shared.Film.2010.mkv": lab.media("film.mkv")}, tmdb=103)
    lab.add_torrent(name)
    until("somebody's download", lambda: lab.torrents().get(h, {}).get("progress") == 1, 60)
    t.request(friend, 103, storage="local")
    [i] = t.wait_item("the local file", 103, saved, 120)
    until("the download to be let go", lambda: not [d for d in boss("GET", "/queue")["downloads"] if d["title"]["label"] == "Shared Film (2010)" and d["state"] in ("active", "importing")], 30)
    time.sleep(1)
    t.ok("somebody's torrent stays", h in lab.torrents() and os.path.exists(lab.path("dl/torrents", name, "Shared.Film.2010.mkv")))


@part
def deleting(t):
    """Removing a title takes everything along"""
    lab = t.lab
    title = t.title(20, "tv")
    folder = os.path.dirname(os.path.dirname(title["items"][0]["library_path"]))
    t.people["friend"].refused(403, "DELETE", f"/library/{title['id']}")
    t.people["boss"]("DELETE", f"/library/{title['id']}")
    t.ok("its folder is gone", not os.path.exists(folder))
    t.ok("and it can be requested again", t.title(20, "tv") is None)
    id = t.title(3)["id"]
    [stream] = t.items(3)
    link = stream["library_path"]
    t.admin("DELETE", f"/library/{id}")
    t.ok("a stream's link, too", not os.path.lexists(link) and not [f for f in glob.glob(lab.path("mount/managed/*/*")) if f.split("/")[-2] == str(stream["id"])])
    for path in ("/library", "/queue", "/history", "/calendar?from=2015-01-01&to=2016-01-01", "/system", "/discover/trending", "/discover/tv"):
        t.admin("GET", path)
    t.ok("every page still loads", True)


@part
def shutdown(t):
    """A clean stop"""
    lab = t.lab
    log = open(lab.path("plexstream.log")).read()
    t.ok("no secrets in the log", not [s for s in (TMDB_KEY, INDEXER_KEY, SUBS_KEY, "sab-key", "correct horse") if s in log])
    t.ok("no panics in the log", "panicked" not in log)
    lab.kill_plexstream(signal.SIGTERM)
    t.ok("unmounts when stopped", not os.path.ismount(lab.path("mount")))
    lab.start_plexstream()


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--work")
    p.add_argument("--keep", action="store_true")
    p.add_argument("--encoder", default="software")
    p.add_argument("--only")
    p.add_argument("--binary", default=os.path.join(REPO, "target/debug/plexstream"))
    args = p.parse_args()
    lab = Lab(args)
    test = Test(lab)
    failed = False
    start = time.time()
    try:
        for f in PARTS:
            if args.only and f.__name__ not in ("accounts", "configure", "approval", *args.only.split(",")):
                continue
            print(f"\n{f.__name__}: {f.__doc__}")
            f(test)
        print(f"\nall {test.checks} checks passed in {time.time() - start:.0f} s")
    except (AssertionError, Refused) as e:
        failed = True
        print(f"\nFAILED: {e}\nlogs are in {lab.work}")
    finally:
        if args.keep:
            print(f"left running: {lab.url} (root / correct horse); stop with ctrl-c")
            try:
                signal.pause()
            except KeyboardInterrupt:
                pass
        lab.stop()
        if not args.work and not failed:
            shutil.rmtree(lab.work, ignore_errors=True)
    sys.exit(failed)


if __name__ == "__main__":
    main()
