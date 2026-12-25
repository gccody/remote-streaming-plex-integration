// Finding titles, asking for them, and deciding on what others asked for.

import { STATES, action, api, dialog, empty, field, get, h, image, live, plural, post, poster, toast, when, confirm } from "./ui.js";
import { inLibrary } from "./library.js";

const LISTS = [["trending", "Popular"], ["movies", "Movies"], ["tv", "TV shows"], ["upcoming", "Coming soon"]];
/** Kept while one looks at a title and comes back. */
const kept = { list: "trending", q: "", wall: null, at: 0 };

export async function discover(me) {
  const wall = h("ul", { class: "wall" });
  const more = h("div", {});
  const tabs = h("div", { class: "tabs" });
  const lists = LISTS.filter(([id]) => id !== "upcoming" || me.upcoming);
  let turn = 0;
  const load = async (page) => {
    const now = ++turn;
    const path = kept.q ? `/search?q=${encodeURIComponent(kept.q)}&page=${page}` : `/discover/${kept.list}?page=${page}`;
    const r = await get(path);
    if (now !== turn) return;
    if (page === 1) wall.replaceChildren();
    const seen = new Set([...wall.querySelectorAll("a")].map((a) => a.getAttribute("href")));
    wall.append(...r.results.filter((c) => !seen.has(`/title/${c.kind}/${c.tmdb}`)).map((c) => poster(c)));
    more.replaceChildren(!wall.children.length ? empty("Nothing found", `No movie or show is called “${kept.q}”. Check the spelling, or try the original title.`)
      : page < r.pages ? action("Show more", () => load(page + 1)) : "");
  };
  const show = () => {
    tabs.replaceChildren(...lists.map(([id, text]) => h("button", { type: "button", "aria-pressed": String(!kept.q && kept.list === id),
      onclick: () => { kept.q = input.value = ""; kept.list = id; reload(); } }, text)));
  };
  const reload = () => { show(); return load(1).catch((e) => toast(e.message, true)); };
  let timer;
  const input = h("input", { type: "search", value: kept.q, placeholder: "Search movies and shows", "aria-label": "Search movies and shows",
    oninput: () => { clearTimeout(timer); timer = setTimeout(() => { kept.q = input.value.trim(); reload(); }, 350); } });
  show();
  await load(1);
  return [
    h("h1", {}, "What do you want to watch?"),
    h("form", { class: "search", role: "search", onsubmit: (e) => { e.preventDefault(); clearTimeout(timer); kept.q = input.value.trim(); reload(); } }, input),
    tabs, wall, more,
  ];
}

// -------------------------------------------------------------------- a title

export async function title(me, kind, tmdb) {
  const load = () => get(`/media/${kind}/${tmdb}`);
  const d = await load();
  const facts = [d.year, d.runtime && `${d.runtime} min`, kind === "tv" && plural(d.seasons.length, "season"),
    d.rating > 0 && `rated ${d.rating.toFixed(1)}`].filter(Boolean).join(", ");
  const src = image(d.poster, 500);
  const drop = h("div", { class: "backdrop" });
  if (d.backdrop) drop.style.backgroundImage = `url("${image(d.backdrop, 1280)}")`;
  const below = h("div", { class: "stack" });
  const update = async (fresh) => {
    const v = fresh ?? await load();
    below.replaceChildren(...[request(me, v, update), v.library_id && await inLibrary(me, v, update)].filter(Boolean));
  };
  await update(d);
  return [
    h("div", { class: "hero" }, drop, h("div", { class: "facts" },
      h("div", { class: "poster" }, src ? h("img", { src, alt: "" }) : h("span", {}, d.name)),
      h("div", { class: "stack" }, h("h1", {}, d.name),
        h("p", { class: "dim" }, facts), d.genres?.length > 0 && h("p", {}, d.genres.join(", ")),
        h("p", { class: "overview" }, d.overview)))),
    below,
  ];
}

/** The ticket to ask for a title, or what became of it. */
function request(me, d, update) {
  const tv = d.kind === "tv";
  const asked = new Set(d.pending.flatMap((p) => p.seasons ?? d.seasons.map((s) => s.number)));
  if (!me.may(tv ? "request_tv" : "request_movies")) return null;
  if (!tv && d.pending.length) {
    return h("p", { class: "note" }, d.pending[0].mine ? "You requested this. " : "This is requested. ", "It is waiting for approval; ",
      h("a", { href: "/requests" }, "see your requests"), ".");
  }
  if (!tv && d.library_id) return null;
  if (tv && d.all_seasons) return null;
  const free = d.seasons.filter((s) => !s.listed && !asked.has(s.number));
  if (tv && !free.length && d.seasons.length) {
    return d.pending.length ? h("p", { class: "note" }, "The other seasons are requested and wait for approval.") : null;
  }

  const want = { storage: me.default_storage, all: tv && !d.library_id && !d.pending.length };
  const picked = new Set(free.map((s) => s.number));
  const list = h("div", {});
  const drawList = () => list.replaceChildren(!tv || want.all ? "" : h("fieldset", {}, h("legend", {}, "Which seasons?"),
    d.seasons.map((s) => h("label", { class: "check" },
      h("input", { type: "checkbox", disabled: !free.includes(s), checked: free.includes(s) && picked.has(s.number),
        onchange: (e) => { e.target.checked ? picked.add(s.number) : picked.delete(s.number); } }),
      h("span", {}, s.name, h("small", {}, plural(s.episodes, "episode"), s.listed ? ", in the library" : asked.has(s.number) ? ", requested" : ""))))));
  drawList();
  const radio = (name, group, value, text, help) => h("label", { class: "check" },
    h("input", { type: "radio", name, checked: want[group] === value, onchange: () => { want[group] = value; drawList(); } }),
    h("span", {}, text, h("small", {}, help)));
  const choose = me.may("choose_storage");
  const keep = { online: "It is streamed from the internet.", local: "It is also saved on the server in high quality." };
  const send = action(me.may("auto_approve") ? "Get it" : "Request it", async () => {
    const r = await post("/requests", { kind: d.kind, tmdb: d.tmdb, seasons: !tv || want.all ? null : [...picked],
      storage: choose ? want.storage : null });
    toast(r.status === "approved" ? "Approved. It will be ready in a moment." : "Requested. You can follow it under Requests.");
    await update();
  }, { class: "main" });
  return h("div", { class: "ticket" },
    h("div", { class: "face" }, h("div", {},
      h("h2", {}, d.library_id ? "Get more seasons" : `Get ${d.name}`),
      !choose && h("p", {}, keep[want.storage]),
      tv && !d.library_id && !d.pending.length && h("fieldset", {}, h("legend", {}, "How much of it?"),
        radio("much", "all", true, "Every season", "New ones are added as they come out."),
        radio("much", "all", false, "Some seasons", "Pick them below.")),
      list,
      choose && h("fieldset", {}, h("legend", {}, "Where should it live?"),
        radio("where", "storage", "online", "Online only", "Ready within minutes, takes no space."),
        radio("where", "storage", "local", "On the server", "Streamed at first, then replaced by a saved copy with subtitles.")))),
    h("div", { class: "stub" }, send));
}

// ------------------------------------------------------------------- requests

export async function requests(me) {
  const decides = me.may("approve_requests") || me.may("approve_step");
  const box = await live(() => get("/requests"), (r) => {
    const waiting = r.requests.filter((x) => x.status === "pending");
    const rest = r.requests.filter((x) => x.status !== "pending");
    if (!r.requests.length) {
      return empty(decides ? "Nobody asked for anything yet" : "You haven't requested anything yet",
        "Find a movie or show, and request it there.", h("a", { class: "button", href: "/" }, "Go to Discover"));
    }
    return [
      waiting.length ? h("section", {}, waiting.map((x) => ticket(me, x, r.steps, () => box.update())))
        : h("p", { class: "dim" }, "Nothing is waiting for approval."),
      rest.length > 0 && h("section", { class: "stack" }, h("h2", {}, "Decided"),
        h("div", { class: "rows wide" }, rest.map((x) => decided(me, x, () => box.update())))),
    ];
  }, 8);
  return [h("h1", {}, decides ? "Requests" : "Your requests"), box];
}

const seasons = (r) => r.kind === "movie" ? "Movie" : !r.seasons ? "Every season" : (r.seasons.length === 1 ? "Season " : "Seasons ") + r.seasons.join(", ");
const where = (r) => r.storage === "local" ? "saved on the server" : "online only";

function ticket(me, r, steps, update) {
  const punches = Array.from({ length: steps }, (_, n) => {
    const by = r.approvals.find((a) => a.step === n && a.approved);
    return by ? ["done", `Approved by ${by.user ?? "someone"}`] : n === r.step ? ["now", r.waiting_for ? `Waiting for ${r.waiting_for}` : "Waiting for approval"]
      : ["todo", "Then the next approval"];
  });
  punches.push(["todo", "Ready to stream"]);
  if (r.storage === "local") punches.push(["todo", "Saved on the server"]);
  const src = image(r.poster, 185);
  return h("article", { class: "ticket" },
    h("div", { class: "face" }, src && h("img", { src, alt: "" }),
      h("div", {}, h("h2", {}, h("a", { href: `/title/${r.kind}/${r.tmdb}` }, r.name, r.year ? ` (${r.year})` : "")),
        h("p", {}, `${seasons(r)}, ${where(r)}`),
        h("p", { class: "small" }, r.mine ? "Requested by you " : `Requested by ${r.user ?? "someone"} `, when(r.created)),
        r.approvals.filter((a) => a.note).map((a) => h("p", { class: "small" }, `${a.user ?? "Someone"}: “${a.note}”`)),
        h("div", { class: "row" },
          r.may_decide && [
            action("Approve", async () => { await post(`/requests/${r.id}/approve`); toast(`Approved ${r.name}.`); await update(); }, { class: "main" }),
            action("Deny", () => deny(r, update)),
            me.may("choose_storage") && action(r.storage === "local" ? "Approve as online only" : "Approve and save on the server", async () => {
              await post(`/requests/${r.id}/approve`, { storage: r.storage === "local" ? "online" : "local" });
              toast(`Approved ${r.name}.`);
              await update();
            }),
          ],
          r.mine && action("Withdraw", async () => { await api("DELETE", `/requests/${r.id}`); toast("Request withdrawn."); await update(); })))),
    h("div", { class: "stub" }, punches.map(([state, text]) => h("div", { class: "punch " + state }, text))));
}

const deny = (r, update) => {
  const v = { note: "" };
  return dialog(`Deny ${r.name}?`, (close) => [
    field({ key: "note", label: `Reason, for ${r.user ?? "the requester"}`, help: "Optional." }, v),
    h("div", { class: "actions" }, h("button", { type: "button", onclick: () => close() }, "Cancel"),
      action("Deny", async () => { await post(`/requests/${r.id}/deny`, v); close(); toast(`Denied ${r.name}.`); await update(); }, { class: "main" })),
  ]);
};

function decided(me, r, update) {
  const last = r.approvals.at(-1);
  const how = r.status === "denied" ? "Denied" : last ? "Approved" : "Approved automatically";
  return h("div", {},
    h("div", {}, h("a", { href: `/title/${r.kind}/${r.tmdb}` }, h("strong", {}, r.name, r.year ? ` (${r.year})` : "")),
      h("div", { class: "dim small" }, `${seasons(r)}, ${where(r)}. `, r.mine ? "Requested by you " : `Requested by ${r.user} `, when(r.created))),
    h("div", { class: "state" },
      h("span", { class: r.status === "denied" ? "stop" : r.state === "available" ? "go" : "" },
        r.status === "denied" ? "Denied" : STATES[r.state] ?? "Removed since"),
      h("div", { class: "dim small" }, `${how}${last?.user ? ` by ${last.user}` : ""}${last?.note ? `: ${last.note}` : ""}`)),
    me.may("approve_requests") ? action("Clear", async () => {
      if (!await confirm("Clear this request?", "It leaves this list, and no longer counts towards the limit of whoever made it. The title stays.", "Clear")) return;
      await api("DELETE", `/requests/${r.id}`);
      await update();
    }, { class: "plain", "aria-label": `Clear the request for ${r.name}` }) : h("span", {}));
}

