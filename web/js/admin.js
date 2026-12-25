// Settings, people and their roles.

import { action, api, bytes, confirm, dialog, field, get, h, menu, plural, post, toast, when } from "./ui.js";

// ------------------------------------------------------------------- people

const PERMISSIONS = [
  ["admin", "Everything, settings included"],
  ["manage_users", "Add and change people"],
  ["approve_requests", "Approve requests, and see everyone's"],
  ["manage_library", "Change and remove titles, and see downloads"],
  ["request_movies", "Request movies"],
  ["request_tv", "Request TV shows"],
  ["auto_approve", "Get requests without approval"],
  ["choose_storage", "Choose between online only and saved on the server"],
];

export async function people(me) {
  const refresh = () => dispatchEvent(new Event("refresh"));
  const [users, roles] = await Promise.all([get("/users"), get("/roles")]);
  const admin = me.may("admin");
  const roleField = { key: "role_id", label: "Role", type: "select", options: roles.map((r) => [r.id, r.name]) };

  const edit = (u) => {
    const v = u ? { username: u.username, email: u.email ?? "", role_id: u.role.id, disabled: u.disabled, password: "" }
      : { username: "", email: "", role_id: roles.at(-1).id, password: "" };
    return dialog(u ? u.username : "Add someone", (close) => [
      field({ key: "username", label: "Username" }, v),
      field({ key: "email", label: "Email", type: "email" }, v),
      field(roleField, v),
      field({ key: "password", label: u ? "New password" : "Password", type: "password", help: u ? "Leave it empty to keep the current one." : "At least 8 characters." }, v),
      u && field({ key: "disabled", label: "Disable this account", type: "bool" }, v),
      h("div", { class: "actions" }, h("button", { type: "button", onclick: () => close() }, "Cancel"),
        action(u ? "Save" : "Add", async () => {
          const body = { ...v };
          if (u && !body.password) delete body.password;
          if (u) await api("PATCH", `/users/${u.id}`, body); else await post("/users", body);
          close();
          toast(u ? "Saved." : `Added ${v.username}.`);
          refresh();
        }, { class: "main" })),
    ]);
  };
  const remove = async (u) => {
    if (!await confirm(`Remove ${u.username}?`, "Their requests are removed from the list. Titles they requested stay.", "Remove")) return;
    await api("DELETE", `/users/${u.id}`);
    toast(`Removed ${u.username}.`);
    refresh();
  };

  const editRole = (r) => {
    const v = structuredClone(r ?? { id: 0, name: "", permissions: ["request_movies", "request_tv"], movie_quota: 0, season_quota: 0, quota_days: 7 });
    return dialog(r ? r.name : "Add a role", (close) => [
      field({ key: "name", label: "Name" }, v),
      field({ key: "permissions", label: "People with this role can", type: "many", options: PERMISSIONS }, v),
      h("div", { class: "pair" },
        field({ key: "movie_quota", label: "Movies they may request", type: "number", help: "0 means no limit." }, v),
        field({ key: "season_quota", label: "Seasons they may request", type: "number", help: "0 means no limit." }, v),
        field({ key: "quota_days", label: "In how many days", type: "number", min: 1 }, v)),
      h("div", { class: "actions" }, h("button", { type: "button", onclick: () => close() }, "Cancel"),
        action(r ? "Save" : "Add", async () => { await post("/roles", v); close(); toast("Role saved."); refresh(); }, { class: "main" })),
    ]);
  };

  return [
    h("h1", {}, "People"),
    h("section", { class: "stack" },
      h("div", { class: "rows wide" }, users.map((u) => h("div", {},
        h("div", {}, h("strong", {}, u.username), u.id === me.id && h("span", { class: "dim" }, " (you)"), h("div", { class: "dim small" }, u.email ?? "", u.plex ? " Signs in with Plex." : "")),
        h("div", { class: "state" }, u.disabled ? h("span", { class: "stop" }, "Disabled") : u.role.name,
          h("div", { class: "dim small" }, `${plural(u.requests, "request")}, ${u.last_seen ? `last here ${when(u.last_seen)}` : "never signed in"}`)),
        menu(`More for ${u.username}`, [["Edit", () => edit(u)], u.id !== me.id && ["Remove", () => remove(u)]])))),
      action("Add someone", () => edit(), { class: "main" })),
    h("section", { class: "stack" }, h("h2", {}, "Roles"),
      h("div", { class: "rows wide" }, roles.map((r) => h("div", {},
        h("div", {}, h("strong", {}, r.name), h("div", { class: "dim small" }, r.permissions.length
          ? PERMISSIONS.filter(([p]) => r.permissions.includes(p)).map(([, t]) => t).join(". ") + "." : "Can only look around.")),
        h("div", { class: "state dim small" }, [r.movie_quota && plural(r.movie_quota, "movie"), r.season_quota && plural(r.season_quota, "season")].filter(Boolean).join(" and ")
          + (r.movie_quota || r.season_quota ? ` every ${r.quota_days} days` : "No limit on requests")),
        admin ? menu(`More for ${r.name}`, [["Edit", () => editRole(r)], ["Remove", async () => {
          if (!await confirm(`Remove the role ${r.name}?`, "This only works once nobody has it.", "Remove")) return;
          await api("DELETE", `/roles/${r.id}`);
          refresh();
        }]]) : h("span", {})))),
      admin && action("Add a role", () => editRole())),
  ];
}

// ----------------------------------------------------------------- settings

const STORAGE = [["online", "Online only"], ["local", "Saved on the server"]];
const PROVIDER_NAMES = (p) => p.charAt(0).toUpperCase() + p.slice(1);
const RESOLUTIONS = [[480, "480p"], [720, "720p"], [1080, "1080p"], [2160, "4K"]];

/** Each page of the settings: sections as the server stores them, and their fields. */
const pages = (x) => ({
  general: ["General", [
    { section: "requests", title: "Requests", fields: [
      { key: "default_storage", label: "Where titles live", type: "select", options: STORAGE, help: "For people who may not choose." },
      { key: "approval_chain", label: "Who approves requests, in order", type: "pick", ordered: true, options: x.roles.map((r) => [r.id, r.name]), add: "Add a role",
        help: "Each role in turn must approve a request. Leave it empty for a single approval by anyone who may approve requests. An admin's approval always settles it." },
    ] },
    { section: "metadata", title: "Titles and posters", test: "metadata", fields: [
      { key: "api_key", label: "TMDB API key", type: "password", help: "Free with an account at themoviedb.org. Without one, a slower public mirror is used, without the list of what is coming soon." },
      { key: "url", label: "TMDB address", help: "Only for a proxy.", placeholder: "https://api.themoviedb.org/3" },
    ] },
  ]],
  online: ["Streaming", [
    { section: "online", title: "Streams", intro: "Approved titles are streamed from the first of these that has them.", fields: [
      { key: "enabled", label: "Add a stream of each approved title", type: "bool" },
      { key: "use_sources", label: "Use the sources of the configuration file", type: "bool", help: "Titles found by the [[sources]] in plexstream.toml." },
      { key: "providers", label: "Built-in providers, in order", type: "pick", ordered: true, options: x.providers.map((p) => [p, PROVIDER_NAMES(p)]), add: "Add a provider" },
    ], list: { key: "custom", title: "Your own servers", add: "Add a server", intro: "Tried first. Addresses can use {tmdb}, {imdb}, {tvdb}, {title}, {year}, {season} and {episode} ({season2} and {episode2} have two digits).",
      blank: { id: "", name: "", movie_url: "", episode_url: "", headers: {} }, fields: () => [
        { key: "name", label: "Name" },
        { key: "movie_url", label: "Address of a movie", placeholder: "https://media.example.com/movies/{tmdb}.mp4" },
        { key: "episode_url", label: "Address of an episode", placeholder: "https://media.example.com/tv/{tvdb}/s{season2}e{episode2}.mp4" },
        { key: "headers", label: "Extra headers", type: "headers", help: "One per line." },
      ] } },
  ]],
  downloads: ["Downloads", [
    { section: "indexers", title: "Indexers", intro: "Where releases are searched: Prowlarr, Jackett, NZBHydra2, or any Torznab or Newznab address.", list: { title: "", add: "Add an indexer", test: "indexers",
      blank: { id: "", name: "", enabled: true, protocol: "torrent", url: "", api_key: "", movie_categories: [2000], tv_categories: [5000], priority: 25, min_seeders: 1 }, fields: (v) => [
        { key: "enabled", label: "Use it", type: "bool" },
        { key: "name", label: "Name" },
        { key: "protocol", label: "Kind", type: "select", options: [["torrent", "Torrents (Torznab)"], ["usenet", "Usenet (Newznab)"]], redraw: true },
        { key: "url", label: "Address", placeholder: "http://prowlarr:9696/1/api" },
        { key: "api_key", label: "API key", type: "password" },
        { key: "movie_categories", label: "Movie categories", type: "numbers" },
        { key: "tv_categories", label: "TV categories", type: "numbers" },
        { key: "priority", label: "Priority", type: "number", help: "Lower is preferred between equal releases." },
        v.protocol === "torrent" && { key: "min_seeders", label: "Seeders needed", type: "number" },
      ] } },
    { section: "clients", title: "Download clients", intro: "The first one for each kind of release gets the downloads.", list: { title: "", add: "Add a client", test: "clients",
      blank: { id: "", name: "", enabled: true, kind: "qbittorrent", url: "", username: "", password: "", api_key: "", category: "plexstream", remote_path: "", local_path: "" }, fields: (v) => [
        { key: "enabled", label: "Use it", type: "bool" },
        { key: "name", label: "Name" },
        { key: "kind", label: "Program", type: "select", options: [["qbittorrent", "qBittorrent"], ["transmission", "Transmission"], ["sabnzbd", "SABnzbd"]], redraw: true },
        { key: "url", label: "Address", placeholder: v.kind === "transmission" ? "http://localhost:9091" : "http://localhost:8080" },
        v.kind !== "sabnzbd" && { key: "username", label: "Username" },
        v.kind !== "sabnzbd" && { key: "password", label: "Password", type: "password" },
        v.kind === "sabnzbd" && { key: "api_key", label: "API key", type: "password" },
        { key: "category", label: "Category", help: "Keeps these downloads apart from others." },
        { key: "remote_path", label: "Its download folder", help: "Only if the client sees its downloads at another path than plexstream does, as in containers." },
        { key: "local_path", label: "The same folder, as plexstream sees it" },
      ] } },
    { section: "downloads", title: "Rules", fields: [
      { key: "online_fallback", label: "Save the stream if no release is found", type: "bool" },
      { key: "online_fallback_hours", label: "Hours to look for a release first", type: "number" },
      { key: "max_active", label: "Downloads at once", type: "number", min: 1 },
      { key: "stalled_hours", label: "Hours without progress before another release is tried", type: "number", help: "0 means never." },
      { key: "min_free_gb", label: "Free space to keep, in GB", type: "number" },
      { key: "remove_after", label: "Remove torrents from the client", type: "select", options: [["import", "Once they are in the library"], ["seeded", "Once the client is done seeding"], ["never", "Never"]] },
    ] },
  ]],
  quality: ["Quality", [
    { section: "profiles", title: "Quality profiles", intro: "What counts as a good release. The first profile is used unless a title says otherwise.", list: { title: "", add: "Add a profile",
      blank: { name: "", min_resolution: 720, max_resolution: 1080, min_mb_per_min: 3, max_mb_per_min: 250, required: [], forbidden: [], preferred: [], languages: ["en"] }, fields: () => [
        { key: "name", label: "Name" },
        { key: "min_resolution", label: "Lowest resolution", type: "select", options: RESOLUTIONS },
        { key: "max_resolution", label: "Highest resolution", type: "select", options: RESOLUTIONS },
        { key: "min_mb_per_min", label: "Smallest size, MB per minute", type: "number" },
        { key: "max_mb_per_min", label: "Largest size, MB per minute", type: "number", help: "0 means no limit." },
        { key: "languages", label: "Languages", type: "pick", options: x.languages, help: "Besides the title's original one." },
        { key: "required", label: "Must contain", type: "words", help: "Words, separated by commas." },
        { key: "forbidden", label: "Must not contain", type: "words" },
        { key: "preferred", label: "Better with", type: "words" },
      ] } },
    { section: "transcode", title: "Conversion", intro: "Every saved file becomes an MP4 that plays without further conversion. Video that already fits is not touched.", fields: [
      { key: "codec", label: "Video format", type: "select", options: [["h264", "H.264: plays on everything"], ["hevc", "HEVC: smaller, not for older devices"], ["av1", "AV1: smallest, recent devices only"]] },
      { key: "encoder", label: "Encoder", type: "select", options: [["auto", "The fastest that works"], ["software", "Processor (slow, smallest files)"], ["nvenc", "NVIDIA (NVENC)"], ["qsv", "Intel (Quick Sync)"], ["vaapi", "AMD or Intel (VAAPI)"]] },
      { key: "quality", label: "Quality", type: "number", min: 1, max: 51, help: "Lower is better and larger. 18 to 28 is sensible." },
      { key: "max_height", label: "Tallest video, in lines", type: "number", min: 240, help: "Larger video is scaled down." },
      { key: "max_kbps_1080p", label: "Highest bitrate for 1080p, in kbit/s", type: "number", min: 500, help: "Scaled for other sizes, and lowered for files that are already smaller." },
      { key: "parallel", label: "Conversions at once", type: "number", min: 1, max: 16 },
      { key: "audio_languages", label: "Audio languages to keep", type: "pick", options: x.languages, help: "Besides the title's original one." },
      { key: "keep_surround", label: "Keep surround sound as a second track", type: "bool" },
    ] },
  ]],
  subtitles: ["Subtitles", [
    { section: "subtitles", title: "Subtitles", fields: [
      { key: "languages", label: "Languages", type: "pick", options: x.languages },
      { key: "hearing_impaired", label: "Prefer subtitles for the hard of hearing", type: "bool" },
      { key: "for_online", label: "Also find them for online-only titles", type: "bool" },
    ], groups: [
      { key: "gestdown", title: "Gestdown", intro: "TV shows only. No account needed.", test: "subtitles-gestdown", fields: [{ key: "enabled", label: "Use it", type: "bool" }] },
      { key: "opensubtitles", title: "OpenSubtitles.com", intro: "Needs a free account and API key.", test: "subtitles-opensubtitles", fields: [
        { key: "enabled", label: "Use it", type: "bool" }, { key: "api_key", label: "API key", type: "password" }, { key: "username", label: "Username" }, { key: "password", label: "Password", type: "password" }] },
      { key: "subdl", title: "SubDL", intro: "Needs a free API key.", test: "subtitles-subdl", fields: [{ key: "enabled", label: "Use it", type: "bool" }, { key: "api_key", label: "API key", type: "password" }] },
    ] },
  ]],
  plex: ["Plex", [
    { section: "plex", title: "Plex server", intro: "Plex is told to look for new files whenever the library changes.", test: "plex", fields: [
      { key: "url", label: "Address", placeholder: "http://localhost:32400", help: "Empty uses the one of the configuration file." },
      { key: "token", label: "Token", type: "password", help: "Not needed if Plex allows this server's address without signing in." },
      { key: "library_path", label: "The library folder, as Plex sees it", help: "Only if it differs, as in containers." },
      { key: "sign_in", label: "Let people sign in with Plex", type: "bool", help: "Anyone this Plex server is shared with gets an account here." },
      { key: "sign_in_role", label: "Their role", type: "select", options: [[null, "The one with the fewest permissions"], ...x.roles.map((r) => [r.id, r.name])] },
    ] },
  ]],
  notifications: ["Notifications", [
    { section: "notifications", title: "Notifications", list: { title: "", add: "Add a notification", test: "notifications",
      blank: { id: "", name: "", enabled: true, kind: "discord", url: "", events: [] }, fields: () => [
        { key: "enabled", label: "Use it", type: "bool" },
        { key: "name", label: "Name" },
        { key: "kind", label: "Send to", type: "select", options: [["discord", "Discord"], ["ntfy", "ntfy"], ["json", "Another service, as JSON"]] },
        { key: "url", label: "Webhook address" },
        { key: "events", label: "What for? (nothing ticked means everything)", type: "many", options: x.events.map((e) => [e.id, e.text]) },
      ] } },
  ]],
});

export async function settings(_me, page = "general") {
  const [s, roles] = await Promise.all([get("/settings"), get("/roles")]);
  const all = pages({ roles, providers: s.providers, events: s.events, languages: s.languages.map((l) => [l.code, l.name.charAt(0).toUpperCase() + l.name.slice(1)]) });
  const names = { ...Object.fromEntries(Object.entries(all).map(([id, [name]]) => [id, name])), system: "System" };
  const content = page === "system" ? await system() : (all[page] ?? all.general)[1].map((p) => section(p, s.settings[p.section]));
  return [
    h("h1", {}, "Settings"),
    h("div", { class: "sides" },
      h("nav", { "aria-label": "Settings" }, Object.entries(names).map(([id, name]) =>
        h("a", { href: `/settings/${id}`, "aria-current": id === page && "page" }, name))),
      h("div", {}, content.map((c) => h("section", { class: "stack" }, c)))),
  ];
}

/** One section: its fields, its list of entries, and a save button. */
function section(p, stored) {
  let value = structuredClone(stored);
  const box = h("div", { class: "stack" });
  const save = h("button", { type: "button", class: "main", disabled: true }, "Save");
  const changed = () => { save.disabled = false; };
  const draw = () => {
    box.replaceChildren(...[
      h("h2", {}, p.title), p.intro && h("p", { class: "dim" }, p.intro),
      p.fields?.map((f) => field(f, value, changed)),
      p.groups?.map((g) => h("div", { class: "entry stack" }, h("h3", {}, g.title), g.intro && h("p", { class: "dim small" }, g.intro),
        g.fields.map((f) => field(f, value[g.key], changed)), tester(g.test, () => value))),
      p.list && entries(p.list, p.list.key ? value[p.list.key] : value, changed),
      h("div", { class: "row" }, save, p.test && tester(p.test, () => value)),
    ].flat().filter(Boolean));
  };
  save.addEventListener("click", async () => {
    save.disabled = true;
    try {
      value = structuredClone(await api("PUT", `/settings/${p.section}`, value));
      draw();
      toast("Saved.");
    } catch (e) { toast(e.message, true); save.disabled = false; }
  });
  draw();
  return box;
}

function entries(l, list, changed) {
  const box = h("div", { class: "stack" });
  const draw = () => box.replaceChildren(...[
    l.title && h("h3", {}, l.title), l.intro && h("p", { class: "dim" }, l.intro),
    ...list.map((v, n) => {
      const el = h("div", { class: "entry stack" });
      const fill = () => el.replaceChildren(...[
        ...l.fields(v).filter(Boolean).map((f) => field(f, v, () => { changed(); if (f.redraw) fill(); })),
        h("div", { class: "row" }, l.test && tester(l.test, () => v),
          n > 0 && h("button", { type: "button", onclick: () => { list.splice(n - 1, 0, list.splice(n, 1)[0]); changed(); draw(); } }, "Move up"),
          h("button", { type: "button", class: "danger", onclick: () => { list.splice(n, 1); changed(); draw(); } }, "Remove")),
      ]);
      fill();
      return el;
    }),
    h("button", { type: "button", onclick: () => { list.push(structuredClone(l.blank)); changed(); draw(); box.querySelectorAll(".entry").item(list.length - 1).scrollIntoView({ block: "center" }); } }, l.add),
  ].filter(Boolean));
  draw();
  return box;
}

/** Try the settings as they are in the form, before saving. */
function tester(what, value) {
  const answer = h("span", { class: "small", role: "status" });
  const b = action("Test", async () => {
    answer.textContent = "Trying…";
    answer.className = "small dim";
    try {
      const r = await post(`/test/${what}`, value());
      answer.textContent = `It works: ${r.message}`;
      answer.className = "small go";
    } catch (e) {
      answer.textContent = e.message;
      answer.className = "small stop";
    }
  });
  return h("div", { class: "row" }, b, answer);
}

async function system() {
  const s = await get("/system");
  const convert = { convert: false };
  const encoder = { software: "Processor", nvenc: "NVIDIA (NVENC)", qsv: "Intel (Quick Sync)", vaapi: "VAAPI", auto: "Automatic" }[s.encoder];
  const key = h("input", { readonly: true, type: "password", value: s.api_key, "aria-label": "API key" });
  const facts = [
    ["Version", s.version],
    ["Library", `${s.library.path}, ${bytes(s.library.free ?? 0)} free`],
    ["Work folder", `${s.work.path}, ${bytes(s.work.free ?? 0)} free`],
    ["Streams are mounted at", s.mount],
    ["Converts with", `${encoder}, to ${{ h264: "H.264", hevc: "HEVC", av1: "AV1" }[s.codec]}`],
    ["Plex", s.plex ?? "Not set up"],
    ["Titles", `${plural(s.movies, "movie")} and ${plural(s.shows, "show")}, ${bytes(s.size)} saved`],
  ];
  return [
    [h("h2", {}, "This server"), h("div", { class: "scroll" }, h("table", {}, h("tbody", {}, facts.map(([k, v]) => h("tr", {}, h("th", { scope: "row" }, k), h("td", { class: "long" }, v))))))],
    [h("h2", {}, "Files that are there already"),
      h("p", { class: "dim" }, "Movies and shows you put into the library folder yourself can be taken in, so they show up here. Name folders like “Sintel (2010)”, or add the TMDB number: “Sintel (2010) {tmdb-45745}”."),
      field({ key: "convert", label: "Also convert them", type: "bool", help: "The originals are replaced by the converted files." }, convert),
      action("Take them in", async () => {
        if (convert.convert && !await confirm("Convert your files?", "Each file is replaced once its converted copy is complete. This cannot be undone.", "Convert them")) return;
        await post("/adopt", convert);
        toast("Looking through the library folder. The result appears under Activity.");
      })],
    [h("h2", {}, "API key"), h("p", { class: "dim" }, "For scripts and other programs, in the X-Api-Key header. It can do everything an admin can."),
      h("div", { class: "row" }, h("div", { class: "grow" }, key),
        h("button", { type: "button", onclick: (e) => { const hide = key.type === "text"; key.type = hide ? "password" : "text"; e.target.textContent = hide ? "Show" : "Hide"; } }, "Show"),
        action("Replace", async () => {
          if (!await confirm("Replace the API key?", "Programs using the current one stop working until they get the new one.", "Replace")) return;
          await post("/system/api-key");
          dispatchEvent(new Event("refresh"));
        }))],
  ];
}
