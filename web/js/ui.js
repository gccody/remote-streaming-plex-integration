// Small helpers every page uses: elements, API calls, dialogs, forms.

/** Create an element: h("a", { href: "/" }, "text", child, [children]). */
export function h(tag, props, ...kids) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props ?? {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k === "class") el.className = v;
    else if (k === "value" || k === "checked" || k === "disabled" || k === "selected") el[k] = v;
    else el.setAttribute(k, v === true ? "" : v);
  }
  add(el, kids);
  return el;
}

function add(el, kids) {
  for (const k of kids) {
    if (Array.isArray(k)) add(el, k);
    else if (k !== null && k !== undefined && k !== false) el.append(k);
  }
}

/** Call the API. Fails with a message meant for people. */
export async function api(method, path, body) {
  let r;
  try {
    r = await fetch("/api/v1" + path, {
      method,
      headers: { "X-Plexstream": "1", ...(body === undefined ? {} : { "Content-Type": "application/json" }) },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch {
    const up = await fetch("/health", { cache: "no-store" }).then((r) => r.ok, () => false);
    throw new Error(up
      ? "The server is running, but this request didn't get through. An ad blocker may have stopped it: allow this site there, then try again."
      : "The server can't be reached. Is it running?");
  }
  const text = await r.text();
  let v = null;
  try { v = text ? JSON.parse(text) : null; } catch { /* not JSON */ }
  if (!r.ok) {
    const e = new Error(sentence(v?.error ?? text ?? `HTTP ${r.status}`));
    e.status = r.status;
    if (r.status === 401 && !path.startsWith("/login")) dispatchEvent(new Event("signed-out"));
    throw e;
  }
  return v;
}
export const get = (path) => api("GET", path);
export const post = (path, body = {}) => api("POST", path, body);

const sentence = (s) => s.charAt(0).toUpperCase() + s.slice(1);

export function toast(text, bad = false) {
  const el = h("div", { class: bad ? "bad" : "" }, text);
  document.getElementById("toasts").append(el);
  setTimeout(() => el.remove(), bad ? 8000 : 4000);
}

/** A button that runs an async action: disabled meanwhile, errors shown. */
export function action(text, run, props = {}) {
  const b = h("button", { type: "button", ...props }, text);
  b.addEventListener("click", async () => {
    b.disabled = true;
    b.classList.add("busy");
    try { await run(); } catch (e) { toast(e.message, true); }
    b.disabled = false;
    b.classList.remove("busy");
  });
  return b;
}

/** A dialog; `fill(close)` returns its content. Resolves when closed. */
export function dialog(title, fill, wide = false) {
  return new Promise((done) => {
    let result;
    const el = h("dialog", { class: wide ? "wide" : "", "aria-label": title });
    const close = (v) => { result = v; el.close(); };
    add(el, [h("h2", {}, title), fill(close)]);
    el.addEventListener("close", () => { el.remove(); done(result); });
    document.body.append(el);
    el.showModal();
  });
}

export const confirm = (title, text, verb) => dialog(title, (close) => [
  h("p", {}, text),
  h("div", { class: "actions" },
    h("button", { type: "button", onclick: () => close(false) }, "Cancel"),
    h("button", { type: "button", class: "main", onclick: () => close(true) }, verb)),
]);

/** "More" actions: [text, run] pairs. */
export function menu(label, items) {
  const el = h("details", { class: "menu" }, h("summary", { "aria-label": label }, "More"),
    h("div", {}, items.filter(Boolean).map(([text, run]) =>
      h("button", { type: "button", onclick: async () => {
        el.open = false;
        try { await run(); } catch (e) { toast(e.message, true); }
      } }, text))));
  el.addEventListener("focusout", (e) => { if (!el.contains(e.relatedTarget)) el.open = false; });
  return el;
}

/** Show what `load` gets with `draw`, and again when it changed. */
export function live(load, draw, seconds = 4) {
  const box = h("div", { class: "stack" });
  let last;
  const update = async () => {
    const v = await load();
    const now = JSON.stringify(v);
    // Not under someone's fingers.
    const using = box.querySelector("details.menu[open]") || (box.contains(document.activeElement)
      && document.activeElement.matches("input, select, textarea"));
    if (now === last || (last && using)) return;
    last = now;
    const open = [...box.querySelectorAll("details[data-key]")].map((d) => [d.dataset.key, d.open]);
    box.replaceChildren();
    add(box, [draw(v)]);
    for (const [key, o] of open) {
      const d = [...box.querySelectorAll("details[data-key]")].find((d) => d.dataset.key === key);
      if (d) d.open = o;
    }
  };
  const loop = async () => {
    if (!box.isConnected) return;
    if (!document.hidden) await update().catch(() => {});
    setTimeout(loop, seconds * 1000);
  };
  setTimeout(loop, seconds * 1000);
  return update().then(() => Object.assign(box, { update }));
}

// ---------------------------------------------------------------- formatting

export const bytes = (n) => n >= 1e12 ? (n / 1e12).toFixed(2) + " TB" : n >= 1e9 ? (n / 1e9).toFixed(1) + " GB"
  : n >= 1e6 ? Math.round(n / 1e6) + " MB" : Math.round(n / 1e3) + " kB";
export const percent = (p) => Math.floor(p * 100) + "%";
export const plural = (n, one, many = one + "s") => `${n} ${n === 1 ? one : many}`;
export function when(ts) {
  const d = Date.now() / 1000 - ts;
  const rel = new Intl.RelativeTimeFormat("en", { numeric: "auto" });
  for (const [unit, s] of [["day", 86400], ["hour", 3600], ["minute", 60]]) {
    if (Math.abs(d) >= s) {
      if (unit === "day" && Math.abs(d) > 30 * s) return new Date(ts * 1000).toLocaleDateString(undefined, { dateStyle: "medium" });
      return rel.format(-Math.round(d / s), unit);
    }
  }
  return "just now";
}
export const day = (iso) => new Date(iso + "T12:00").toLocaleDateString(undefined, { dateStyle: "medium" });
export const today = () => {
  const d = new Date();
  return new Date(d - d.getTimezoneOffset() * 60000).toISOString().slice(0, 10);
};

export const image = (path, width) => !path ? null : /^https?:/.test(path) ? path : `https://image.tmdb.org/t/p/w${width}${path}`;

export const STATES = { available: "Ready", partial: "Partly ready", coming: "On its way", requested: "Requested" };

/** A poster linking to its title. */
export function poster(c, badge = c.state && [c.state, STATES[c.state]], under = c.year) {
  const src = image(c.poster, 342);
  const img = src && h("img", { src, alt: "", loading: "lazy", onerror: (e) => e.target.replaceWith(h("span", {}, c.name)) });
  return h("li", {}, h("a", { href: `/title/${c.kind}/${c.tmdb}` },
    h("div", { class: "poster" }, img || h("span", {}, c.name),
      badge && h("div", { class: "badge " + badge[0] }, badge[1])),
    h("strong", {}, c.name), h("span", { class: "dim small" }, under)));
}

export const empty = (title, text, ...more) => h("div", { class: "empty" }, h("h2", {}, title), h("p", { class: "dim" }, text), more);

// --------------------------------------------------------------------- forms

/**
 * One form field for `value[f.key]`, which it keeps up to date.
 * f: { key, label, type, help, options, placeholder, when }
 */
export function field(f, value, changed = () => {}) {
  const set = (v) => { value[f.key] = v; changed(); };
  const v = value[f.key];
  const help = f.help && h("small", {}, f.help);
  const wrap = (input) => h("label", { class: "field" }, h("span", {}, f.label), input, help);
  switch (f.type) {
    case "bool":
      return h("label", { class: "check" },
        h("input", { type: "checkbox", checked: !!v, onchange: (e) => set(e.target.checked) }),
        h("span", {}, f.label, help));
    case "select":
      return wrap(h("select", { onchange: (e) => set(f.options[e.target.selectedIndex][0]) },
        f.options.map(([o, text]) => h("option", { selected: o === v }, text))));
    case "number":
      return wrap(h("input", { type: "number", min: f.min ?? 0, max: f.max, value: v, required: true,
        oninput: (e) => set(e.target.value === "" ? 0 : Number(e.target.value)) }));
    case "words":
      return wrap(h("input", { value: (v ?? []).join(", "), placeholder: f.placeholder,
        oninput: (e) => set(e.target.value.split(",").map((s) => s.trim()).filter(Boolean)) }));
    case "numbers":
      return wrap(h("input", { value: (v ?? []).join(", "), inputmode: "numeric",
        oninput: (e) => set(e.target.value.split(/[\s,]+/).map(Number).filter((n) => n > 0)) }));
    case "headers":
      return wrap(h("textarea", { rows: 2, placeholder: "Referer: https://example.com/",
        oninput: (e) => set(Object.fromEntries(e.target.value.split("\n").map((l) => l.split(/:(.*)/s))
          .filter((p) => p[0].trim() && p[1]).map((p) => [p[0].trim(), p[1].trim()]))) },
        Object.entries(v ?? {}).map(([k, v]) => `${k}: ${v}`).join("\n")));
    case "pick":
      return picker(f, value, changed);
    case "many":
      return h("fieldset", {}, h("legend", {}, f.label), f.options.map(([o, text]) => h("label", { class: "check" },
        h("input", { type: "checkbox", checked: (value[f.key] ?? []).includes(o), onchange: (e) => {
          const now = (value[f.key] ?? []).filter((x) => x !== o);
          set(e.target.checked ? [...now, o] : now);
        } }), h("span", {}, text))), help);
    default:
      return wrap(h("input", { type: f.type ?? "text", value: v ?? "", placeholder: f.placeholder,
        autocomplete: f.type === "password" ? "new-password" : "off", spellcheck: "false",
        oninput: (e) => set(e.target.value) }));
  }
}

/** An ordered choice of several options. */
function picker(f, value, changed) {
  const box = h("div", { class: "field" });
  const draw = () => {
    const have = value[f.key] ?? [];
    const set = (v) => { value[f.key] = v; changed(); draw(); };
    const name = (o) => f.options.find((x) => x[0] === o)?.[1] ?? o;
    const rest = f.options.filter(([o]) => !have.includes(o));
    box.replaceChildren(h("span", {}, f.label),
      h("div", { class: "chips" },
        have.map((o, n) => h("span", {}, f.ordered && have.length > 1 ? `${n + 1}. ` : "", name(o),
          f.ordered && n > 0 && h("button", { type: "button", "aria-label": `Move ${name(o)} earlier`,
            onclick: () => { const l = [...have]; [l[n - 1], l[n]] = [l[n], l[n - 1]]; set(l); } }, "‹"),
          h("button", { type: "button", "aria-label": `Remove ${name(o)}`, onclick: () => set(have.filter((x) => x !== o)) }, "×"))),
        rest.length > 0 && h("select", { "aria-label": `Add: ${f.label}`, onchange: (e) => set([...have, rest[e.target.selectedIndex - 1][0]]) },
          h("option", {}, f.add ?? "Add"), rest.map(([, text]) => h("option", {}, text)))),
      f.help ? h("small", {}, f.help) : "");
  };
  draw();
  return box;
}

export const go = (path) => { history.pushState(null, "", path); dispatchEvent(new Event("popstate")); };
