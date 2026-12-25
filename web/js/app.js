// Which page to show, and the bar at the top.

import { get, h, empty, post, toast } from "./ui.js";
import * as account from "./account.js";
import * as browse from "./browse.js";
import * as library from "./library.js";
import * as admin from "./admin.js";

const main = document.getElementById("main");
const nav = document.getElementById("nav");
let me = null;
let shown = 0;

const PAGES = [
  // path, page, name in the bar, who sees it there
  [/^\/$/, browse.discover, "Discover", () => true, "/"],
  [/^\/title\/(movie|tv)\/(\d+)$/, browse.title],
  [/^\/requests$/, browse.requests, "Requests", () => true, "/requests"],
  [/^\/library$/, library.library, "Library", () => true, "/library"],
  [/^\/calendar$/, library.calendar, "Calendar", () => true, "/calendar"],
  [/^\/activity$/, library.activity, "Activity", (can) => can("manage_library"), "/activity"],
  [/^\/people$/, admin.people, "People", (can) => can("manage_users"), "/people"],
  [/^\/settings(?:\/(\w+))?$/, admin.settings, "Settings", (can) => can("admin"), "/settings"],
  [/^\/account$/, account.account],
];

async function show() {
  const turn = ++shown;
  const path = location.pathname;
  try {
    if (!me) {
      const status = await get("/status");
      if (status.setup) return draw(turn, account.setup(status, start));
      try { await know(); } catch (e) {
        if (e.status !== 401) throw e;
        return draw(turn, account.login(status, start));
      }
    } else await know();
    bar(path);
    const found = PAGES.map(([re, page]) => [re.exec(path), page]).find(([m]) => m);
    if (!found) return draw(turn, empty("There is nothing here", "The address leads nowhere.", h("a", { href: "/", class: "button" }, "Go to Discover")));
    draw(turn, await found[1](me, ...found[0].slice(1)));
  } catch (e) {
    if (e.status === 401) return;
    draw(turn, empty("This page didn't load", e.message, h("button", { class: "main", onclick: show }, "Try again")));
  }
}

/** Asked for on every page: roles and settings change. */
async function know() {
  const v = await get("/me");
  v.may = (p) => v.can.includes(p);
  me = v;
}

function draw(turn, content) {
  if (turn !== shown) return;
  main.replaceChildren(...[content].flat().filter(Boolean));
  nav.hidden = !me;
  reveal(main.querySelector(".sides > nav"));
  const name = main.querySelector("h1")?.textContent;
  document.title = name ? `${name} - plexstream` : "plexstream";
}

/** On a phone the bar scrolls: show where one is. */
function reveal(bar) {
  const here = bar?.querySelector("[aria-current=page]");
  if (here) bar.scrollLeft = here.offsetLeft - bar.offsetLeft - (bar.clientWidth - here.offsetWidth) / 2;
}

function start() {
  me = null;
  show();
}

function bar(path) {
  const waiting = h("span", {});
  nav.replaceChildren(h("div", {},
    h("a", { href: "/", class: "brand" }, h("img", { src: "/icon.svg", alt: "" }), h("span", {}, "plexstream")),
    h("nav", { "aria-label": "Pages" }, PAGES.filter((p) => p[2] && p[3](me.may)).map(([re, , name, , href]) =>
      h("a", { href, "aria-current": re.test(path) && "page" }, name, name === "Requests" && waiting))),
    h("a", { href: "/account", class: "button", "aria-current": path === "/account" && "page" }, me.username)));
  nav.hidden = false;
  reveal(nav.querySelector("nav"));
  if (me.may("approve_requests") || me.may("approve_step")) {
    get("/requests?status=pending").then((r) => {
      const n = r.requests.filter((r) => r.may_decide).length;
      if (n) waiting.replaceWith(h("span", { class: "count", "aria-label": `${n} waiting for you` }, n));
    }).catch(() => {});
  }
}

addEventListener("popstate", () => { show(); scrollTo(0, 0); });
addEventListener("signed-out", () => {
  if (!me) return;
  me = null;
  toast("You were signed out.");
  show();
});
addEventListener("sign-out", async () => {
  await post("/logout").catch(() => {});
  history.replaceState(null, "", "/");
  start();
});
// Links inside the app don't reload it.
document.addEventListener("click", (e) => {
  const a = e.target.closest?.("a[href^='/']");
  if (!a || a.target || e.ctrlKey || e.metaKey || e.shiftKey || e.button) return;
  e.preventDefault();
  if (a.getAttribute("href") !== location.pathname) history.pushState(null, "", a.getAttribute("href"));
  show();
  scrollTo(0, 0);
  main.focus({ preventScroll: true });
});
addEventListener("refresh", show);
show();
