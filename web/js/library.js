// What is on the server: the library, a title's files, and what is going on.

import { action, api, bytes, confirm, day, dialog, empty, get, go, h, live, menu, percent, plural, post, poster, toast, today, when } from "./ui.js";

const kept = { q: "", show: "all", sort: "name" };

export async function library() {
  const all = await get("/library");
  if (!all.length) {
    return [h("h1", {}, "Library"), empty("The library is empty", "Movies and shows appear here once a request is approved.",
      h("a", { class: "button", href: "/" }, "Go to Discover"))];
  }
  const wall = h("ul", { class: "wall" });
  const sum = h("p", { class: "dim" });
  const FILTERS = {
    all: ["Everything", () => true],
    movie: ["Movies", (t) => t.kind === "movie"],
    tv: ["TV shows", (t) => t.kind === "tv"],
    local: ["On the server", (t) => t.saved > 0],
    online: ["Online only", (t) => t.saved === 0],
    failed: ["Needs attention", (t) => t.failed > 0],
  };
  const SORTS = { name: "By name", added: "Newest first", size: "Largest first" };
  const draw = () => {
    const list = all.filter((t) => FILTERS[kept.show][1](t) && t.name.toLowerCase().includes(kept.q.toLowerCase()));
    if (kept.sort !== "name") list.sort((a, b) => b[kept.sort] - a[kept.sort]);
    const size = list.reduce((n, t) => n + t.size, 0);
    sum.textContent = plural(list.length, "title") + (size ? `, ${bytes(size)} on the server` : "");
    wall.replaceChildren(...list.map((t) => poster(t, badge(t), under(t))));
  };
  draw();
  return [
    h("h1", {}, "Library"),
    h("div", { class: "row" },
      h("div", {}, h("input", { type: "search", value: kept.q, placeholder: "Find in the library", "aria-label": "Find in the library", oninput: (e) => { kept.q = e.target.value; draw(); } })),
      h("div", {}, h("select", { "aria-label": "Show", onchange: (e) => { kept.show = Object.keys(FILTERS)[e.target.selectedIndex]; draw(); } },
        Object.entries(FILTERS).map(([id, [text]]) => h("option", { selected: id === kept.show }, text)))),
      h("div", {}, h("select", { "aria-label": "Order", onchange: (e) => { kept.sort = Object.keys(SORTS)[e.target.selectedIndex]; draw(); } },
        Object.entries(SORTS).map(([id, text]) => h("option", { selected: id === kept.sort }, text))))),
    sum, wall,
  ];
}

function badge(t) {
  if (t.failed) return ["failed", "Needs attention"];
  if (t.working) return ["coming", "Downloading"];
  if (!t.playable) return ["coming", t.out ? "Finding a stream" : "Not out yet"];
  if (t.playable < t.out) return ["partial", `${t.playable} of ${t.out}`];
  return null;
}
const under = (t) => [t.year, t.saved === 0 ? "online" : t.saved < t.items && t.kind === "tv" ? `${t.saved} of ${t.items} saved` : bytes(t.size)].filter(Boolean).join(", ");

// ------------------------------------------------------- one title's files

/** How an item is doing: [text, colour, progress]. */
function state(i, admin) {
  const file = i.local_media;
  const saved = file && `Saved, ${[resolution(file.video), bytes(file.size)].filter(Boolean).join(", ")}`;
  switch (i.local) {
    case "downloading": return [`Downloading ${percent(i.progress)}`, "", i.progress];
    case "downloaded": return ["Waiting to be converted", ""];
    case "processing": {
      const stage = { converting: "Converting", subtitles: "Finding subtitles", importing: "Moving into the library" }[i.local_stage] ?? "Waiting until nobody watches";
      return i.local_stage === "converting" ? [`${stage} ${percent(i.progress)}`, "", i.progress] : [stage, ""];
    }
    case "failed": return [saved ?? (i.playable ? "Streaming, download failed" : "Download failed"), "stop"];
  }
  if (saved) return [saved, "go"];
  if (i.date && i.date > today()) return [`Out ${day(i.date)}`, "dim"];
  if (i.playable) return [i.local === "wanted" ? "Streaming, looking for a download" : "Streaming", i.local === "wanted" ? "" : "go"];
  if (i.local === "wanted") return ["Looking for a download", ""];
  return i.online_tries ? ["No stream found yet", admin ? "stop" : "dim"] : ["Finding a stream", ""];
}

const resolution = (v) => !v ? "" : v.width >= 3000 ? "4K" : v.width >= 1800 ? "1080p" : v.width >= 1200 ? "720p" : `${v.height}p`;

function stateCell(i, admin) {
  const [text, colour, progress] = state(i, admin);
  const trouble = i.local_error ?? (i.playable ? null : i.online_error);
  const langs = [...new Set(i.subs.map((s) => s.lang))];
  return h("div", { class: "state" }, h("span", { class: colour + " num" }, text),
    progress !== undefined && h("progress", { value: progress, max: 1, "aria-label": text }),
    langs.length > 0 && h("div", { class: "dim small" }, `Subtitles: ${langs.join(", ")}`),
    trouble && h("div", { class: "dim small long" }, trouble));
}

/** The files of a title, and what can be done with them. */
export function inLibrary(me, d, reload) {
  const id = d.library_id;
  let box;
  const update = () => box.update();
  const run = (path, text, body = {}) => async () => { const r = await post(`/library/${id}/${path}`, body); toast(typeof text === "function" ? text(r) : text); await update(); };
  const keep = (to, which, name) => async () => {
    if (to === "online" && !await confirm(`Keep ${name} online only?`, "Once a stream is found, files saved on the server are deleted.", "Keep online only")) return;
    await run("storage", to === "local" ? "It will be saved on the server." : "It will be online only.", { storage: to, ...which })();
  };
  const things = (t, which, name, items) => {
    const saved = items.some((i) => i.local_media);
    // Only for what one requested, unless one looks after the library.
    const mine = items.filter((i) => i.may_choose_storage);
    return [
      mine.some((i) => i.storage !== "local") && ["Save on the server", keep("local", which, name)],
      mine.some((i) => i.storage === "local") && ["Keep online only", keep("online", which, name)],
      t.may_manage && ["Try again now", run("retry", "Trying again.", which)],
      t.may_manage && ["Find subtitles", run("subtitles", (r) => r.found ? `Found ${plural(r.found, "subtitle")}.` : "No new subtitles found.", which)],
      t.may_manage && saved && ["Convert again", run("convert", (r) => `${plural(r.queued, "file")} queued for conversion.`, which)],
    ];
  };

  const movie = (t) => {
    const i = t.items[0];
    if (!i) return null;
    return h("div", { class: "rows wide" }, h("div", {},
      h("div", {}, h("strong", {}, i.storage === "local" ? "On the server" : "Online only"),
        t.may_manage && i.library_path && h("div", { class: "dim small long" }, i.library_path)),
      stateCell(i, t.may_manage),
      h("div", { class: "row" },
        t.may_manage && action("Pick a release", () => releases(t, { item: i.id }, t.name, update)),
        (t.may_manage || t.may_choose_storage) && menu("More for this movie", things(t, {}, t.name, t.items)))));
  };

  const season = (t, n, items, only) => {
    const have = items.filter((i) => i.playable).length;
    const which = { seasons: [n] };
    return h("details", { class: "season", "data-key": `s${n}`, open: only },
      h("summary", {}, h("strong", {}, `Season ${n} `), h("span", { class: "dim" }, `${have} of ${items.length} ready`)),
      (t.may_manage || items.some((i) => i.may_choose_storage)) && h("div", { class: "row" },
        t.may_manage && action("Pick a release of the season", () => releases(t, { season: n }, `${t.name}, season ${n}`, update)),
        menu(`More for season ${n}`, things(t, which, `season ${n}`, items))),
      h("div", { class: "rows" }, items.map((i) => h("div", {},
        h("span", { class: "dim num" }, i.episode),
        h("div", {}, i.name || `Episode ${i.episode}`, i.date && h("div", { class: "dim small" }, day(i.date))),
        stateCell(i, t.may_manage),
        t.may_manage || i.may_choose_storage ? menu(`More for episode ${i.episode}`, [
          t.may_manage && ["Pick a release", () => releases(t, { item: i.id }, `${t.name}, season ${n} episode ${i.episode}`, update)],
          ...things(t, { items: [i.id] }, `episode ${i.episode}`, [i])]) : h("span", {})))));
  };

  const draw = (t) => {
    const by = Map.groupBy(t.items, (i) => i.season);
    return [
      h("div", { class: "row spread" }, h("h2", {}, t.kind === "movie" ? "In the library" : "Episodes"),
        (t.may_manage || t.may_choose_storage) && menu(`More for ${t.name}`, [
          ...(t.kind === "tv" ? things(t, {}, t.name, t.items) : []),
          t.may_manage && ["Check for new details", run("refresh", "Checked.")],
          t.may_manage && ["Remove from the library", async () => {
            if (!await confirm(`Remove ${t.name}?`, "Its files on the server and its links are deleted, and downloads are cancelled. It can be requested again.", "Remove")) return;
            await api("DELETE", `/library/${id}`);
            toast(`Removed ${t.name}.`);
            go("/library");
          }],
        ])),
      t.kind === "movie" ? movie(t) : [...by].sort((a, b) => a[0] - b[0]).map(([n, items]) => season(t, n, items, by.size === 1)),
      t.may_manage && options(t, update, reload),
    ];
  };
  return live(() => get(`/library/${id}`), draw).then((b) => box = b);
}

function options(t, update, reload) {
  const patch = async (v, text) => {
    try { await api("PATCH", `/library/${t.id}`, v); toast(text); await update(); } catch (e) { toast(e.message, true); }
  };
  const running = t.downloads.filter((d) => d.state === "active" || d.state === "importing");
  return h("details", { class: "season", "data-key": "options" }, h("summary", {}, h("strong", {}, "Options and history")),
    h("div", { class: "stack" },
      t.kind === "tv" && [
        h("label", { class: "check" }, h("input", { type: "checkbox", checked: t.monitored, onchange: (e) => patch({ monitored: e.target.checked }, "Saved.") }),
          h("span", {}, "Add new episodes as they come out")),
        h("label", { class: "check" }, h("input", { type: "checkbox", checked: t.all_seasons, onchange: async (e) => { await patch({ all_seasons: e.target.checked }, "Saved."); reload(); } }),
          h("span", {}, "Include every season", h("small", {}, "Also those that were not requested."))),
      ],
      h("label", { class: "field" }, h("span", {}, "Quality profile"),
        h("select", { onchange: (e) => patch({ profile: e.target.selectedIndex ? t.profiles[e.target.selectedIndex - 1] : "" }, "Saved. It counts for the next download.") },
          h("option", {}, `Default (${t.profiles[0]})`), t.profiles.map((p) => h("option", { selected: p === t.profile }, p)))),
      running.length > 0 && h("div", {}, h("h3", {}, "Running downloads"), running.map((d) => download(d, update))),
      t.blocklist.length > 0 && h("div", { class: "stack" }, h("h3", {}, "Releases that won't be used again"),
        h("ul", {}, t.blocklist.map((b) => h("li", { class: "small long" }, b.release, h("span", { class: "dim" }, ` (${b.reason})`)))),
        action("Allow them again", async () => { await api("DELETE", `/library/${t.id}/blocklist`); toast("They may be used again."); await update(); })),
      action("Show history", () => dialog(`History of ${t.name}`, (close) => {
        const box = h("div", {});
        history(box, `&title=${t.id}`).catch((e) => toast(e.message, true));
        return [box, h("div", { class: "actions" }, h("button", { type: "button", onclick: () => close() }, "Close"))];
      }, true))));
}

/** Search the indexers and pick a release by hand. */
const releases = (t, which, name, update) => dialog(`Releases of ${name}`, (close) => {
  const box = h("div", { class: "stack" }, h("p", { class: "dim" }, "Asking the indexers…"));
  get(`/library/${t.id}/releases?${new URLSearchParams(which)}`).then((r) => {
    box.replaceChildren(
      ...r.errors.map((e) => h("p", { class: "note bad" }, e)),
      r.releases.length ? h("div", { class: "scroll" }, h("table", {},
        h("thead", {}, h("tr", {}, ["Release", "Size", "Seeders", "Age", ""].map((c) => h("th", { scope: "col" }, c)))),
        h("tbody", {}, r.releases.map((x) => h("tr", {},
          h("td", {}, h("div", { class: "long" }, x.title), h("div", { class: "dim small" }, x.indexer, x.protocol === "usenet" ? ", Usenet" : ""),
            x.rejected.length > 0 && h("div", { class: "stop small" }, x.rejected.join(", "))),
          h("td", { class: "num" }, bytes(x.size)), h("td", { class: "num" }, x.seeders ?? ""),
          h("td", { class: "num" }, x.published ? when(x.published) : ""),
          h("td", {}, x.covers.length > 0 && action("Download", async () => {
            await post(`/library/${t.id}/grab`, { search: r.search, n: x.n });
            toast("Download started.");
            close();
            await update();
          }, { class: x.rejected.length ? "" : "main" }))))))) : h("p", {}, "No indexer has a release of this."));
  }).catch((e) => box.replaceChildren(h("p", { class: "note bad" }, e.message)));
  return [box, h("div", { class: "actions" }, h("button", { type: "button", onclick: () => close() }, "Close"))];
}, true);

// ----------------------------------------------------------------- activity

function download(d, update) {
  const from = { torrent: "Torrent", usenet: "Usenet", online: "Saving the stream" }[d.protocol];
  const text = { active: percent(d.progress), importing: "Being converted", seeding: "Done, still seeding" }[d.state];
  return h("div", {},
    h("div", { class: "long" }, d.title && h("div", {}, link(d.title)), h("div", { class: d.title ? "dim small" : "" }, d.release),
      h("div", { class: "dim small" }, [from, d.indexer && `from ${d.indexer}`, d.size && bytes(d.size)].filter(Boolean).join(", "))),
    h("div", { class: "state" }, h("span", { class: "num" }, text), d.state === "active" && h("progress", { value: d.progress, max: 1, "aria-label": `${d.release}: ${text}` }),
      d.error && h("div", { class: "stop small long" }, d.error)),
    d.state === "active" ? menu(`More for ${d.release}`, [
      ["Cancel, and look for another", async () => { await api("DELETE", `/downloads/${d.id}?block=true`); toast("Cancelled. Looking for another release."); await update(); }],
      ["Cancel, and try again later", async () => { await api("DELETE", `/downloads/${d.id}`); toast("Cancelled."); await update(); }],
    ]) : h("span", {}));
}

const link = (t) => h("a", { href: `/title/${t.kind}/${t.tmdb}` }, h("strong", {}, t.label));

export async function activity() {
  const line = (i) => h("div", {},
    h("div", {}, i.title ? link(i.title) : "", i.title?.kind === "tv" && h("span", { class: "dim" }, ` season ${i.season}, episode ${i.episode}`)),
    stateCell(i, true),
    h("div", {}, action("Try again", async () => { await post(`/library/${i.title_id}/retry`, { items: [i.id] }); toast("Trying again."); await box.update(); }, { class: "plain" })));
  const plain = (i) => { const el = line(i); el.lastChild.replaceChildren(); return el; };
  const part = (name, list, draw) => list.length > 0 && h("section", { class: "stack" }, h("h2", {}, name), h("div", { class: "rows wide" }, list.map(draw)));
  const box = await live(() => get("/queue"), (a) => {
    const active = a.downloads.filter((d) => d.state === "active");
    const seeding = a.downloads.filter((d) => d.state === "seeding");
    const quiet = ![active, a.converting, a.queued].some((l) => l.length);
    return [
      quiet && h("p", { class: "dim" }, "Nothing is being downloaded or converted right now."),
      part("Downloading", active, (d) => download(d, () => box.update())),
      part("Converting", [...a.converting, ...a.queued], plain),
      part("Waiting for a release", a.waiting, line),
      part("Without a stream", a.no_stream, line),
      part("Seeding", seeding, (d) => download(d, () => box.update())),
    ];
  }, 3);
  const past = h("div", {});
  await history(past);
  return [h("h1", {}, "Activity"), box, h("section", { class: "stack" }, h("h2", {}, "History"), past)];
}

async function history(box, filter = "") {
  const rows = h("div", { class: "rows simple" });
  const more = h("div", {});
  const load = async (before) => {
    const list = await get(`/history?${before ? `before=${before}` : ""}${filter}`);
    rows.append(...list.map((e) => h("div", {}, h("div", { class: "long" }, e.message), h("span", { class: "dim small", title: new Date(e.at * 1000).toLocaleString() }, when(e.at)))));
    more.replaceChildren(!rows.children.length ? h("p", { class: "dim" }, "Nothing happened yet.") : list.length === 100 ? action("Show older", () => load(list.at(-1).id)) : "");
  };
  await load();
  box.replaceChildren(rows, more);
}

// ----------------------------------------------------------------- calendar

export async function calendar() {
  const from = new Date(Date.now() - 7 * 86400000).toISOString().slice(0, 10);
  const to = new Date(Date.now() + 90 * 86400000).toISOString().slice(0, 10);
  const list = await get(`/calendar?from=${from}&to=${to}`);
  if (!list.length) return [h("h1", {}, "Calendar"), empty("Nothing is coming up", "New episodes and movies of the library show up here, from a week ago to three months ahead.")];
  const now = today();
  return [h("h1", {}, "Calendar"), ...[...Map.groupBy(list, (i) => i.date)].map(([date, items]) => h("section", { class: "stack" },
    h("h2", {}, date === now ? "Today" : new Date(date + "T12:00").toLocaleDateString(undefined, { weekday: "long", day: "numeric", month: "long" })),
    h("div", { class: "rows simple" }, items.map((i) => h("div", {},
      h("div", {}, h("a", { href: `/title/${i.kind}/${i.tmdb}` }, h("strong", {}, i.name)),
        i.kind === "tv" && h("span", { class: "dim" }, ` season ${i.season}, episode ${i.episode}${i.episode_name ? `: ${i.episode_name}` : ""}`)),
      h("span", { class: i.playable ? "go" : "dim" }, i.playable ? "Ready" : date > now ? "" : "Not found yet"))))))];
}
