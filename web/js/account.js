// Getting in, and one's own account.

import { action, field, get, h, post, api, toast } from "./ui.js";

function form(fields, verb, submit) {
  const value = {};
  const problem = h("p", { class: "stop", role: "alert" });
  const button = h("button", { class: "main" }, verb);
  const el = h("form", { onsubmit: async (e) => {
    e.preventDefault();
    button.disabled = true;
    problem.textContent = "";
    try { await submit(value); } catch (e) { problem.textContent = e.message; }
    button.disabled = false;
  } }, fields.map((f) => {
    const el = field(f, value);
    const input = el.querySelector("input");
    input.required = true;
    input.autocomplete = f.fill;
    return el;
  }), problem, button);
  return el;
}

export const setup = (_status, done) => h("div", { class: "door" },
  h("h1", {}, "Set up your server"),
  h("p", { class: "dim" }, "Create the admin account. It can add everyone else, and change every setting."),
  form([
    { key: "username", label: "Username", fill: "username" },
    { key: "password", label: "Password", type: "password", help: "At least 8 characters.", fill: "new-password" },
  ], "Create account", async (v) => { await post("/setup", v); done(); }));

export const login = (status, done) => h("div", { class: "door" },
  h("h1", {}, "Sign in"),
  form([
    { key: "username", label: "Username", fill: "username" },
    { key: "password", label: "Password", type: "password", fill: "current-password" },
  ], "Sign in", async (v) => { await post("/login", v); done(); }),
  status.plex && [h("div", { class: "or" }, "or"), withPlex("Sign in with Plex", done)]);

/** Open Plex's own page, and wait until someone signed in there. */
function withPlex(text, done) {
  const b = action(text, async () => {
    // Opened right on the click, or browsers block it.
    const w = open("", "plex", "popup,width=600,height=750");
    try {
      const { url, state } = await post("/plex/start");
      if (w) w.location = url; else throw new Error("Allow pop-ups for this page to sign in with Plex.");
      for (let n = 0; n < 300; n++) {
        await new Promise((r) => setTimeout(r, 2000));
        const r = await post("/plex/check", { state });
        if (!r.waiting) { w.close(); return done(r); }
        if (w.closed && n > 2) throw new Error("Signing in with Plex was cancelled.");
      }
      throw new Error("Signing in with Plex took too long.");
    } catch (e) { w?.close(); throw e; }
  });
  return h("div", {}, b);
}

export async function account(me) {
  const status = await get("/status");
  const mail = { email: me.email ?? "" };
  const pw = {};
  const q = me.role;
  const limits = [
    q.movie_quota && `${q.movie_quota} movies`,
    q.season_quota && `${q.season_quota} seasons`,
  ].filter(Boolean);
  return [
    h("h1", {}, me.username),
    h("p", { class: "dim" }, `Your role is ${q.name}. `, limits.length
      ? `You can request ${limits.join(" and ")} every ${q.quota_days} days.` : ""),
    h("section", { class: "stack" }, h("h2", {}, "Email"),
      field({ key: "email", label: "Address", type: "email" }, mail),
      action("Save email", async () => { await api("PATCH", "/me", mail); me.email = mail.email; toast("Email saved."); })),
    h("section", { class: "stack" }, h("h2", {}, me.password ? "Change password" : "Set a password"),
      me.password && field({ key: "current", label: "Current password", type: "password" }, pw),
      field({ key: "password", label: "New password", type: "password", help: "At least 8 characters. You are signed out everywhere else." }, pw),
      action("Save password", async () => {
        await api("PATCH", "/me", pw);
        me.password = true;
        toast("Password saved.");
        dispatchEvent(new Event("refresh"));
      })),
    h("section", { class: "stack" }, h("h2", {}, "Plex"),
      me.plex ? h("p", {}, "Your Plex account is linked: you can sign in with it.")
        : status.plex ? withPlex("Link your Plex account", () => { me.plex = true; toast("Plex account linked."); dispatchEvent(new Event("refresh")); })
          : h("p", { class: "dim" }, "Signing in with Plex is turned off on this server.")),
    h("section", {}, action("Sign out", () => dispatchEvent(new Event("sign-out")))),
  ];
}
