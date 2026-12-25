"""Stand-ins for the internet: one HTTP server playing TMDB, indexers,
subtitle sites, video hosts, plex.tv and a webhook receiver, and a Usenet
server. All content is generated test footage."""

import hashlib
import json
import os
import re
import socketserver
import threading
import time
import urllib.parse
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from xml.sax.saxutils import escape, quoteattr

TMDB_KEY = "tmdb-key"
INDEXER_KEY = "indexer-secret"
SUBS_KEY = "subs-key"


class World:
    """What the fake internet offers. Tests change it while things run."""

    def __init__(self, files):
        self.files = files  # folder served under /files
        self.movies = {}
        self.shows = {}
        self.torrents = []  # releases: dicts for the feed
        self.nzbs = []
        self.nzb_files = {}  # name -> bytes
        self.articles = {}  # message id -> encoded lines
        self.subtitles = {}  # (tmdb, season, episode) -> srt text
        self.hooks = []
        self.pins = {}
        self.plex_server = "none"
        self.plex_users = {}
        self.broken = set()  # path prefixes that answer 500
        self.slow = 0  # bytes per second for /files (0 = no limit)
        self.log = []
        self.lock = threading.Lock()

    def requests(self, prefix):
        with self.lock:
            return [p for p in self.log if p.startswith(prefix)]


def card(kind, id, t):
    return {
        "id": id,
        "media_type": kind,
        ("title" if kind == "movie" else "name"): t["name"],
        ("release_date" if kind == "movie" else "first_air_date"): t["date"],
        "overview": t.get("overview", "Test footage."),
        "poster_path": t.get("poster"),
        "backdrop_path": t.get("backdrop"),
        "vote_average": 7.5,
        "original_language": t.get("language", "en"),
    }


def handler(world, base):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *a):
            pass

        def reply(self, status, body, ctype="application/json", headers=()):
            if not isinstance(body, bytes):
                body = (body if isinstance(body, str) else json.dumps(body)).encode()
            self.send_response(status)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            for k, v in headers:
                self.send_header(k, v)
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def do_HEAD(self):
            self.do_GET()

        def do_POST(self):
            n = int(self.headers.get("Content-Length") or 0)
            self.body = self.rfile.read(n)
            self.route()

        def do_GET(self):
            self.body = b""
            self.route()

        def route(self):
            u = urllib.parse.urlsplit(self.path)
            q = dict(urllib.parse.parse_qsl(u.query))
            path = urllib.parse.unquote(u.path)
            with world.lock:
                world.log.append(self.path)
            try:
                if any(path.startswith(b) for b in world.broken):
                    return self.reply(500, "broken for a test", "text/plain")
                for prefix, f in ROUTES.items():
                    if path.startswith(prefix):
                        return f(self, path[len(prefix) :], q)
                self.reply(404, {"error": "nothing here"})
            except (BrokenPipeError, ConnectionResetError):
                self.close_connection = True

        # ------------------------------------------------------------- TMDB

        def tmdb(self, path, q):
            if q.get("api_key") != TMDB_KEY:
                return self.reply(401, {"status_message": "Invalid API key"})
            everything = [("movie", i, t) for i, t in world.movies.items()]
            everything += [("tv", i, t) for i, t in world.shows.items()]
            page = lambda l: {"page": 1, "total_pages": 1, "results": [card(*c) for c in l]}
            if path == "search/multi":
                want = q["query"].lower()
                return self.reply(200, page([c for c in everything if want in c[2]["name"].lower()]))
            if path.startswith("trending/"):
                return self.reply(200, page(everything))
            if path in ("movie/popular", "movie/upcoming"):
                return self.reply(200, page([c for c in everything if c[0] == "movie"]))
            if path == "tv/popular":
                return self.reply(200, page([c for c in everything if c[0] == "tv"]))
            if m := re.fullmatch(r"movie/(\d+)", path):
                t = world.movies.get(int(m[1]))
                if t:
                    v = card("movie", int(m[1]), t)
                    v |= {"runtime": t["runtime"], "imdb_id": t.get("imdb"), "status": "Released"}
                    v |= {"genres": [{"id": 1, "name": "Animation"}], "external_ids": {}}
                    return self.reply(200, v)
            if m := re.fullmatch(r"tv/(\d+)", path):
                t = world.shows.get(int(m[1]))
                if t:
                    v = card("tv", int(m[1]), t)
                    v["episode_run_time"] = [t["runtime"]]
                    v["status"] = t.get("status", "Ended")
                    v["external_ids"] = {"tvdb_id": t.get("tvdb"), "imdb_id": t.get("imdb")}
                    v["seasons"] = [
                        {"season_number": n, "name": f"Season {n}", "episode_count": len(e)}
                        for n, e in t["seasons"].items()
                    ]
                    return self.reply(200, v)
            if m := re.fullmatch(r"tv/(\d+)/season/(\d+)", path):
                t = world.shows.get(int(m[1]))
                if t and int(m[2]) in t["seasons"]:
                    episodes = [
                        {"episode_number": n, "name": name, "air_date": date, "runtime": t["runtime"]}
                        for n, name, date in t["seasons"][int(m[2])]
                    ]
                    return self.reply(200, {"episodes": episodes})
            self.reply(404, {"status_message": "not found"})

        # --------------------------------------------------------- indexers

        def indexer(self, releases, q):
            xml = "application/rss+xml"
            if q.get("t") == "caps":
                return self.reply(
                    200,
                    '<?xml version="1.0"?><caps><searching>'
                    '<search available="yes" supportedParams="q"/>'
                    '<tv-search available="yes" supportedParams="q,season,ep,tvdbid"/>'
                    '<movie-search available="yes" supportedParams="q,imdbid,tmdbid"/>'
                    "</searching></caps>",
                    xml,
                )
            if q.get("apikey") != INDEXER_KEY:
                return self.reply(200, '<error code="100" description="Incorrect user credentials"/>', xml)

            def wanted(r):
                if q["t"] == "movie":
                    if "tmdbid" in q or "imdbid" in q:
                        return q.get("tmdbid") == str(r.get("tmdb")) or (
                            "imdb" in r and q.get("imdbid", "x").lstrip("t") == r["imdb"].lstrip("t")
                        )
                elif q["t"] == "tvsearch" and "tvdbid" in q:
                    if q["tvdbid"] != str(r.get("tvdb")):
                        return False
                    m = re.search(r"S(\d+)(?:E(\d+))?", r["title"])
                    if "season" in q and int(m[1]) != int(q["season"]):
                        return False
                    return "ep" not in q or (m[2] and int(m[2]) == int(q["ep"]))
                words = re.findall(r"\w+", q.get("q", "").lower())
                return all(w in r["title"].lower() for w in words)

            items = "".join(
                f"<item><title>{escape(r['title'])}</title><guid>{escape(r['link'])}</guid>"
                f"<pubDate>Sat, 01 Aug 2026 10:00:00 +0000</pubDate><size>{r['size']}</size>"
                f"<enclosure url={quoteattr(r['link'] + '?apikey=' + INDEXER_KEY)} length=\"{r['size']}\" type=\"x\"/>"
                f"<torznab:attr name=\"seeders\" value=\"{r.get('seeders', 5)}\"/>"
                f"<torznab:attr name=\"size\" value=\"{r['size']}\"/></item>"
                for r in releases
                if wanted(r)
            )
            self.reply(
                200,
                '<?xml version="1.0"?><rss xmlns:torznab="http://torznab.com/schemas/2015/feed">'
                f"<channel>{items}</channel></rss>",
                xml,
            )

        def torznab(self, path, q):
            self.indexer(world.torrents, q)

        def newznab(self, path, q):
            self.indexer(world.nzbs, q)

        def grab(self, path, q):
            if q.get("apikey") != INDEXER_KEY:
                return self.reply(403, "no", "text/plain")
            data = world.nzb_files.get(path)
            self.reply(200 if data else 404, data or b"", "application/octet-stream")

        # ------------------------------------------------------------ video

        def serve(self, path, q):
            full = os.path.realpath(os.path.join(world.files, path))
            if not full.startswith(os.path.realpath(world.files) + "/") or not os.path.isfile(full):
                return self.reply(404, "", "text/plain")
            size = os.path.getsize(full)
            start, end = 0, size - 1
            m = re.match(r"bytes=(\d+)-(\d*)", self.headers.get("Range") or "")
            if m:
                start, end = int(m[1]), min(int(m[2] or end), end)
                if start > end:
                    return self.reply(416, "", "text/plain")
            self.send_response(206 if m else 200)
            types = {".m3u8": "application/vnd.apple.mpegurl", ".mp4": "video/mp4"}
            self.send_header("Content-Type", types.get(os.path.splitext(full)[1], "application/octet-stream"))
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("Content-Length", str(end - start + 1))
            if m:
                self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
            self.end_headers()
            if self.command == "HEAD":
                return
            with open(full, "rb") as f:
                f.seek(start)
                left = end - start + 1
                while left:
                    data = f.read(min(left, 65536))
                    self.wfile.write(data)
                    left -= len(data)
                    if world.slow:
                        time.sleep(len(data) / world.slow)

        # -------------------------------------------------------- subtitles

        def opensubtitles(self, path, q):
            if self.headers.get("Api-Key") != SUBS_KEY:
                return self.reply(403, {"message": "You cannot consume this service"})
            if path == "login":
                v = json.loads(self.body)
                if v != {"username": "sub", "password": "titles"}:
                    return self.reply(401, {"message": "Error, invalid username/password"})
                return self.reply(200, {"token": "t0ken", "base_url": "", "user": {}})
            if path == "infos/user":
                return self.reply(200, {"data": {"remaining_downloads": 20}})
            if path == "subtitles":
                key = (int(q.get("tmdb_id") or q.get("parent_tmdb_id") or 0), int(q.get("season_number") or 0), int(q.get("episode_number") or 0))
                if key not in world.subtitles or q.get("languages") != "en":
                    return self.reply(200, {"data": []})
                return self.reply(200, {"data": [{"id": "1", "attributes": {
                    "language": "en", "download_count": 10, "hearing_impaired": False, "foreign_parts_only": False,
                    "release": "x", "files": [{"file_id": hash(key) % 10**6, "file_name": "x.srt"}],
                    "feature_details": {"tmdb_id": key[0]}, "_": key}}]})
            if path == "download":
                if self.headers.get("Authorization") != "Bearer t0ken":
                    return self.reply(401, {"message": "Unauthorized"})
                want = json.loads(self.body)["file_id"]
                for key in world.subtitles:
                    if hash(key) % 10**6 == want:
                        return self.reply(200, {"link": f"{base()}/srt/{'-'.join(map(str, key))}", "remaining": 19})
            self.reply(404, {"message": "?"})

        def srt(self, path, q):
            self.reply(200, world.subtitles[tuple(map(int, path.split("-")))], "text/plain")

        # ------------------------------------------------- webhook, plex.tv

        def hook(self, path, q):
            with world.lock:
                world.hooks.append(json.loads(self.body))
            self.reply(200, {})

        def plextv(self, path, q):
            token = self.headers.get("X-Plex-Token")
            if path == "pins":
                id = len(world.pins) + 1
                world.pins[id] = None
                return self.reply(201, {"id": id, "code": f"code{id}", "authToken": None})
            if m := re.fullmatch(r"pins/(\d+)", path):
                return self.reply(200, {"id": int(m[1]), "authToken": world.pins.get(int(m[1]))})
            user = world.plex_users.get(token)
            if not user:
                return self.reply(401, {})
            if path == "user":
                return self.reply(200, user)
            if path == "resources":
                shared = [{"clientIdentifier": world.plex_server, "provides": "server"}] if user["shared"] else []
                return self.reply(200, shared)
            self.reply(404, {})

        # -------------------------------- a Plex server, when no real one is

        def plex(self, path, q):
            if path == "identity":
                return self.reply(200, {"MediaContainer": {"machineIdentifier": world.plex_server}})
            if path == "library/sections":
                dirs = [{"key": str(n), "title": d, "Location": [{"path": f"{world.library}/{d}"}]}
                        for n, d in enumerate(["Movies", "TV Shows"], 1)]
                return self.reply(200, {"MediaContainer": {"Directory": dirs}})
            self.reply(200, {})

    ROUTES = {
        "/tmdb/": Handler.tmdb,
        "/torznab/api": Handler.torznab,
        "/newznab/api": Handler.newznab,
        "/grab/": Handler.grab,
        "/files/": Handler.serve,
        "/opensubtitles/": Handler.opensubtitles,
        "/srt/": Handler.srt,
        "/hook": Handler.hook,
        "/plextv/api/v2/": Handler.plextv,
        "/plex/": Handler.plex,
    }
    return Handler


class Server(ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 128

    def handle_error(self, request, client_address):
        pass


def serve_http(world):
    """Start the HTTP server; returns its base URL."""
    url = {}
    server = Server(("127.0.0.1", 0), handler(world, lambda: url["base"]))
    url["base"] = f"http://127.0.0.1:{server.server_port}"
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return url["base"]


# -------------------------------------------------------------------- torrents


def bencode(v):
    if isinstance(v, int):
        return b"i%de" % v
    if isinstance(v, str):
        v = v.encode()
    if isinstance(v, bytes):
        return b"%d:%s" % (len(v), v)
    if isinstance(v, list):
        return b"l" + b"".join(map(bencode, v)) + b"e"
    return b"d" + b"".join(bencode(k) + bencode(v[k]) for k in sorted(v)) + b"e"


def make_torrent(path, web_seed):
    """A .torrent for a file or folder, fetched from a web seed. Returns the
    file and its info hash."""
    piece = 1 << 18
    name = os.path.basename(path)
    files = [path]
    if os.path.isdir(path):
        files = sorted(os.path.join(d, f) for d, _, fs in os.walk(path) for f in fs)
    data = b"".join(open(f, "rb").read() for f in files)
    info = {"name": name, "piece length": piece}
    info["pieces"] = b"".join(hashlib.sha1(data[i : i + piece]).digest() for i in range(0, len(data), piece))
    if os.path.isdir(path):
        info["files"] = [
            {"length": os.path.getsize(f), "path": os.path.relpath(f, path).split("/")} for f in files
        ]
    else:
        info["length"] = len(data)
    t = {"info": info, "url-list": [web_seed], "announce": "http://127.0.0.1:9/announce"}
    return bencode(t), hashlib.sha1(bencode(info)).hexdigest()


# ---------------------------------------------------------------------- Usenet


def yenc(data, name, part, parts, begin, size):
    table = bytes((i + 42) % 256 for i in range(256))
    out = bytearray(b"=ybegin part=%d total=%d line=128 size=%d name=%s\r\n" % (part, parts, size, name.encode()))
    out += b"=ypart begin=%d end=%d\r\n" % (begin + 1, begin + len(data))
    enc = data.translate(table)
    for i in range(0, len(enc), 128):
        line = bytearray()
        for b in enc[i : i + 128]:
            if b in (0, 10, 13, 61):
                line += bytes((61, (b + 64) % 256))
            else:
                line.append(b)
        # Dot-stuffing, as NNTP wants it.
        out += (b"." if line[:1] == b"." else b"") + line + b"\r\n"
    out += b"=yend size=%d part=%d pcrc32=%08x\r\n" % (len(data), part, zlib.crc32(data))
    return bytes(out)


def post_to_usenet(world, path, broken=False):
    """Post a file; returns its NZB."""
    name = os.path.basename(path)
    data = open(path, "rb").read()
    chunk = 500_000
    parts = -(-len(data) // chunk)
    segments = []
    for n in range(parts):
        id = f"{hashlib.md5(f'{path}{n}'.encode()).hexdigest()}@test"
        body = yenc(data[n * chunk : (n + 1) * chunk], name, n + 1, parts, n * chunk, len(data))
        if not broken:
            world.articles[id] = body
        segments.append(f'<segment bytes="{len(body)}" number="{n + 1}">{id}</segment>')
    return (
        '<?xml version="1.0" encoding="UTF-8"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
        f'<file poster="t@test" date="{int(time.time()) - 86400}" subject="&quot;{escape(name)}&quot; yEnc (1/{parts})">'
        f"<groups><group>alt.test</group></groups><segments>{''.join(segments)}</segments></file></nzb>"
    ).encode()


def serve_nntp(world):
    class Handler(socketserver.StreamRequestHandler):
        def handle(self):
            send = lambda s: self.wfile.write(s.encode() + b"\r\n")
            try:
                send("200 hello")
                while line := self.rfile.readline():
                    cmd, _, arg = line.decode("latin-1").strip().partition(" ")
                    cmd, id = cmd.upper(), arg.strip().strip("<>")
                    if cmd in ("BODY", "ARTICLE"):
                        body = world.articles.get(id)
                        if body is None:
                            send("430 no such article")
                            continue
                        send(f"{222 if cmd == 'BODY' else 220} 0 <{id}>")
                        if cmd == "ARTICLE":
                            send(f"Message-ID: <{id}>\r\nSubject: test\r\n")
                        self.wfile.write(body + b".\r\n")
                    elif cmd in ("STAT", "HEAD"):
                        send(f"223 0 <{id}>" if id in world.articles else "430 no such article")
                    elif cmd == "AUTHINFO":
                        send("381 more" if arg.upper().startswith("USER") else "281 welcome")
                    elif cmd == "QUIT":
                        send("205 bye")
                        return
                    elif cmd == "CAPABILITIES":
                        send("101 list\r\nVERSION 2\r\nREADER\r\n.")
                    else:
                        send("200 ok")
            except OSError:
                pass

    class Nntp(socketserver.ThreadingTCPServer):
        daemon_threads = True
        allow_reuse_address = True

    server = Nntp(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server.server_address[1]
