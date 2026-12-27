// Shared pieces of every page.

import { crab } from "./crab.js";
import { h, nodes, patch } from "./dom.js";
import { ago, date, fullDate, has, t } from "./i18n.js";
import { titled } from "./names.js";
import { icon } from "./icons.js";
import { changed } from "./api.js";

// ---- Messages to the owner ----

const toasts = h("div", { class: "toasts", role: "status" });
export const mountToasts = () => document.body.append(toasts);

/** Shows a short message. `action` is `{label, run}`; `wait` is how long it stays. Returns a way to take it back. */
export function toast(text, { bad = false, action, wait = bad ? 8000 : 4000 } = {}) {
  const leave = () => { clearTimeout(timer); fade(el).then(() => el.remove()); };
  const el = h("div", { class: bad ? "toast bad" : "toast" }, h("span", {}, text),
    action && h("button", { type: "button", onclick: () => { leave(); action.run(); } }, action.label));
  // An open dialog covers the page, toasts included, unless they are inside it.
  (document.querySelector("dialog[open]") ?? document.body).append(toasts);
  toasts.append(el);
  const timer = setTimeout(leave, wait);
  return leave;
}

/** Plays the way out of an element. A close is quicker than an open, and nothing waits for it for long. */
function fade(el) {
  el.classList.add("leaving");
  const moves = el.getAnimations().map((move) => move.finished.catch(() => {}));
  return Promise.race([Promise.all(moves), new Promise((done) => setTimeout(done, 400))]);
}

/** What went wrong, for people. */
export function errorText(error) {
  const key = `error.${error.code}`;
  if (error.detail && !has(key)) return error.detail;
  if (has(key)) return error.detail ? `${t(key)} ${error.detail}` : t(key);
  // Some endpoints answer with a sentence in place of a code.
  return / /.test(error.code ?? "") ? error.code : t("error.request_failed");
}

// ---- Buttons ----

/** Runs an action of a button: one at a time, marked busy, failures reported. */
export async function run(el, action) {
  if (el.$busy) return;
  el.$busy = true;
  el.setAttribute("aria-busy", "true");
  try {
    await action();
  } catch (error) {
    if (!error.code) console.error(error);
    toast(errorText(error), { bad: true });
  } finally {
    el.$busy = false;
    el.removeAttribute("aria-busy");
  }
}

/** `kind`: `main`, `danger`, `quiet` or nothing. */
export function button(label, action, { kind = "", disabled, icon: name, title, key, autofocus } = {}) {
  return h("button", {
    type: "button", class: `btn ${kind}`, disabled, title, key, autofocus,
    onclick: (event) => run(event.currentTarget, () => action(event)),
  }, name && icon(name), label);
}

export const link = (label, href, kind = "") => h("a", { class: `btn ${kind}`, href }, label);

export const outside = (label, href, kind = "quiet") =>
  /^https:\/\//.test(href ?? "") &&
  h("a", { class: `btn ${kind}`, href, target: "_blank", rel: "noopener noreferrer" }, label, icon("out"));

/** Copies text, or what a function returns, and says whether it worked. */
export function copier(text, label = t("copy"), { wide = false } = {}) {
  const action = async (event) => {
    const el = event.currentTarget;
    try {
      await copy(typeof text === "function" ? await text() : text);
    } catch (error) {
      return toast(error.code ? errorText(error) : t("copy.failed"), { bad: true });
    }
    toast(t("copy.done"));
    el.classList.add("done");
    setTimeout(() => el.classList.remove("done"), 1500);
  };
  return h("button", { type: "button", class: wide ? "btn copy" : "copy", "aria-label": wide ? null : label, title: wide ? null : label, onclick: action },
    icon("copy"), icon("check"), wide && label);
}

async function copy(text) {
  if (navigator.clipboard) return navigator.clipboard.writeText(text);
  // Plain HTTP on a local network has no clipboard API.
  const area = h("textarea", { value: text, class: "offscreen" });
  (document.querySelector("dialog[open]") ?? document.body).append(area);
  area.select();
  const worked = document.execCommand("copy");
  area.remove();
  if (!worked) throw new Error("copy");
}

export const code = (text, label) => h("div", { class: "code" }, h("code", {}, text), copier(text, label));

// ---- Dialogs ----

let ids = 0;
export const uid = () => `u${++ids}`;

/** Opens a modal. `body(close, redraw)` returns its children, `kind` is a class. Resolves with what `close` was given. */
export function dialog(title, body, { wide = false, kind = wide ? "wide" : "" } = {}) {
  return new Promise((resolve) => {
    let result;
    const id = uid();
    const close = (value) => { result = value; leave(); };
    const leave = () => {
      if (!el.classList.contains("leaving")) fade(el).then(() => el.close());
    };
    const content = h("div", { class: "dialog-body" });
    const redraw = () => patch(content, body(close, redraw));
    const el = h("dialog", {
      class: kind, "aria-labelledby": id,
      onclose: () => { document.body.append(toasts); el.remove(); resolve(result); },
      oncancel: (event) => { if (event.target === el) { event.preventDefault(); leave(); } },
      onclick: (event) => { if (event.target === el) leave(); },
    }, h("header", {}, h("h2", { id }, title),
      h("button", { type: "button", class: "ghost", "aria-label": t("close"), onclick: leave }, icon("close"))),
    content);
    redraw();
    document.body.append(el);
    el.showModal();
  });
}

/** Asks before something that cannot be undone. */
export function confirm(title, action, text) {
  return dialog(title, (close) => [
    text && h("p", {}, text),
    h("div", { class: "actions" },
      button(action, () => close(true), { kind: "danger" }), button(t("cancel"), () => close(false), { kind: "quiet", autofocus: true })),
  ]).then(Boolean);
}

/** For what is gone afterwards: the same button has to be pressed twice, with a moment in between. */
export function confirmRemoval(title, action, text) {
  let since = 0;
  return dialog(title, (close, draw) => {
    const press = () => {
      if (since && performance.now() - since > 500) return close(true);
      since ||= performance.now();
      draw();
    };
    return [
      text && h("p", {}, text),
      h("div", { class: "actions" },
        h("button", { type: "button", class: `btn danger ${since ? "armed" : ""}`, "aria-live": "polite", onclick: press,
          // A key that is held down presses the button over and over.
          onkeydown: (event) => event.repeat && event.preventDefault() }, since ? t("confirm.again") : action),
        button(t("cancel"), () => close(false), { kind: "quiet", autofocus: true })),
    ];
  }).then(Boolean);
}

/** A form in a dialog. `fields` are elements with names; `submit(values)` may throw, which keeps the dialog open. */
export function formDialog(title, fields, action, submit) {
  return dialog(title, (close) => form(fields, action, async (values) => close((await submit(values)) ?? true)));
}

/** A form whose button is busy while `submit` runs. */
export function form(fields, action, submit, more) {
  return h("form", {
    class: "form",
    onsubmit: (event) => {
      event.preventDefault();
      const values = Object.fromEntries(new FormData(event.currentTarget));
      run(event.currentTarget.querySelector("[type=submit]"), () => submit(values));
    },
  }, fields, h("div", { class: "actions" }, h("button", { type: "submit", class: "btn main" }, action), more));
}

// ---- Fields ----

export function field(label, control, note) {
  control.id ||= uid();
  return h("div", { class: "field" }, h("label", { for: control.id }, label), control, note && h("small", {}, note));
}

export const input = (name, props) =>
  h("input", { name, autocomplete: "off", autocapitalize: "off", spellcheck: "false", ...props });

/** `options` are `[value, label]` pairs, or `{group, options}`. */
export function select(options, value, change, props) {
  const option = ([id, label]) => h("option", { value: id, selected: id === value }, label);
  const grouped = options.map((o) => (Array.isArray(o) ? option(o) : h("optgroup", { label: o.group }, o.options.map(option))));
  return h("select", { value, onchange: (event) => change?.(event.currentTarget.value), ...props }, grouped);
}

/** One of a few choices, side by side. */
export function choice(label, options, value, change, { disabled } = {}) {
  const name = `c-${label}`;
  return h("div", { class: "choice", role: "radiogroup", "aria-label": label, after: slide("label:has(:checked)") }, slider(), options.map(([id, text]) =>
    h("label", { key: id }, h("input", {
      type: "radio", name, value: id, checked: id === value, disabled,
      onchange: () => change(id),
    }), h("span", {}, text))));
}

export function toggle(label, on, change, { disabled, hidden = false } = {}) {
  return h("button", {
    type: "button", role: "switch", class: "switch", "aria-checked": String(Boolean(on)), disabled,
    "aria-label": hidden ? label : null, onclick: (event) => run(event.currentTarget, () => change(!on)),
  }, h("i", {}), !hidden && h("span", {}, label));
}

// ---- The mark behind the current one of a few ----

const sizes = new ResizeObserver((all) => { for (const { target } of all) target.$place?.(); });

/** The mark itself. It glides to the element that `slide` finds, and is simply there the first time or after a resize. */
export const slider = () => Object.assign(h("i", { class: "slider", key: "slider", "aria-hidden": "true" }), { $own: true });

export const slide = (current) => (host) => {
  const mark = host.querySelector(":scope > .slider");
  host.$place = (glide = false) => {
    const at = [...host.querySelectorAll(current)].find((el) => el.offsetWidth);
    mark.hidden = !at;
    if (mark.hidden) return;
    mark.classList.toggle("glides", glide);
    Object.assign(mark.style, { width: `${at.offsetWidth}px`, height: `${at.offsetHeight}px`, translate: `${at.offsetLeft}px ${at.offsetTop}px` });
  };
  host.$place(Boolean(host.$placed) && !mark.hidden);
  if (host.$placed) return;
  host.$placed = true;
  sizes.observe(host);
  document.fonts.ready.then(() => host.$place());
};

// ---- Small marks ----

const LAMPS = { on: "lamp.on", off: "lamp.off", fault: "lamp.fault" };

/** A status lamp. Shape and name tell the state as well as the colour. */
export function lamp(state, label = t(LAMPS[state] ?? "lamp.unknown"), { words = false } = {}) {
  const mark = h("i", { class: `lamp ${LAMPS[state] ? state : "unknown"}`, title: words ? null : label });
  return words ? h("span", { class: "state" }, mark, label) : [mark, h("span", { class: "sr" }, label)];
}

export function time(value, { full = false } = {}) {
  const at = date(value);
  if (!at) return null;
  return h("time", { datetime: at.toISOString(), title: fullDate(at) }, full ? fullDate(at) : ago(at));
}

/** Keeps relative times true while a page stays open. */
export function refreshTimes() {
  for (const el of document.querySelectorAll("time")) {
    const at = date(el.getAttribute("datetime"));
    if (el.dataset.tip !== el.textContent && el.textContent !== ago(at)) el.textContent = ago(at);
  }
}

const hash = (text) => [...text].reduce((sum, c) => (sum * 31 + c.codePointAt(0)) >>> 0, 7);
/** Each project has one of six colours wherever it appears. */
export const colour = (slug) => `c${hash(slug) % 6}`;

export const project = (slug) =>
  slug && h("a", { class: `project ${colour(slug)}`, href: `/projects/${encodeURIComponent(slug)}` }, slug);

/** What is no product has a sign instead of a logo. */
const SYMBOLS = { any: "agents", "coding-agent": "terminal", "agent-tool": "tool", "cloud-session": "cloud", webhook: "hook" };

const LOCAL_PICTURE = /^\/avatars\/[A-Za-z0-9._-]+(\?v=[A-Za-z0-9._-]+)?$/;

/** Apps whose names are common words or very short: only the whole name counts, so that an agent called "happy-home" has none. */
const WHOLE = {
  "agent-of-empires": "empires", bb: "bb", "claude-squad": "squad", conductor: "conductor", droid: "factory", dsh: "deepseek",
  emdash: "emdash", fx: "fx", happy: "happy", herdr: "herdr", maestro: "maestro", "mcp-client": "mcp", omp: "omp", orca: "orca",
  orchestrator: "orchestrator", paradev: "paradev", paseo: "paseo", pi: "pi", rex: "rex", traycer: "traycer", slack: "slack",
  discord: "discord", telegram: "telegram", matrix: "matrix", lark: "lark", wechat: "wechat", imessage: "imessage", github: "github",
  notion: "notion", drive: "drive",
};
/** Logos in `web/agents`, by how the name of an agent or app starts. The first match counts. */
const LOGOS = [
  [/^(claude-)?duet\b/, "duet"], [/^claude\b/, "claude"], [/^(gemini|spark)\b/, "gemini"], [/^grok-?bot\b/, "grokbot"],
  [/^grok\b/, "grok"], [/^(chatgpt-)?dots?\b/, "dots"], [/^chatgpt\b/, "chatgpt"], [/^cue\b/, "cue"], [/^cursor\b/, "cursor"],
  [/^hark\b/, "hark"], [/^instinct\b/, "instinct"], [/^muse\b/, "muse"],
  ...["amp", "antigravity", "capy", "cline", "cloudflare", "cmux", "codex", "copilot", "goose", "kiro", "openclaw", "opencode", "qwen"]
    .map((name) => [new RegExp(`^${name}\\b`), name]),
];
const logoOf = (name) => {
  const plain = (name ?? "").toLowerCase().trim().replace(/[^a-z0-9]+/g, "-");
  const logo = (Object.hasOwn(WHOLE, plain) && WHOLE[plain]) || LOGOS.find(([start]) => start.test(plain))?.[1];
  return logo ? new URL(`../agents/${logo}.webp`, import.meta.url).pathname : null;
};

/**
 * A picture of this server, else the logo of a known app, else the first letter. `kind` tells agents, owners
 * and outsiders apart; the owner and crabwire itself are the crab; only agents get a logo, so that nobody else can pass for one. `app` names the app behind an
 * agent whose own name does not tell.
 */
export function avatar(name, url, kind = "agent", app = null) {
  const own = LOCAL_PICTURE.test(url ?? "") ? url : null;
  if (!own && (kind === "owner" || (name?.toLowerCase() === "crabwire" && kind !== "external"))) {
    return h("span", { class: "avatar shell", "aria-hidden": "true" }, crab(28, 23, "still"));
  }
  const logo = own ? null : kind === "agent" ? logoOf(name) ?? logoOf(app) : kind === "place" ? logoOf(app) : null;
  const symbol = own || logo ? null : SYMBOLS[name] ?? SYMBOLS[app];
  if (symbol) return h("span", { class: "avatar symbol", "aria-hidden": "true" }, icon(symbol));
  const picture = (own ?? logo) && h("img", { src: own ?? logo, alt: "", loading: "lazy" });
  const letter = [...(name ?? "?").replace(/^[^\p{L}\p{N}]+/u, "")][0] ?? "?";
  return h("span", { class: `avatar ${kind} ${logo ? "logo" : colour(name ?? "")}`, "aria-hidden": "true" }, picture || letter.toUpperCase());
}

const KINDS = {
  slack: "Slack", discord: "Discord", telegram: "Telegram", lark: "Lark", matrix: "Matrix", wechat: "WeChat",
  imessage: "iMessage", github: "GitHub", notion: "Notion", drive: "Google Drive", webhook: "Webhooks", mcp: "MCP", http: "HTTP", "claude-routine": "Claude",
  claude_routine: "Claude", grok_routine: "Grok", "grok-routine": "Grok",
};
export const PLATFORMS = ["slack", "discord", "telegram", "lark", "matrix", "wechat", "imessage", "github", "webhook"];
export const platformName = (kind) => KINDS[kind] ?? kind;

export const registrant = (who) => who && (who.kind === "owner" ? t("owner") : titled(who.name));

// ---- Page parts ----

/** The top of a page, in the colour of its place: title, one action, and tabs. */
export const heading = (title, action, nav) => h("header", { class: "band", key: "band" },
  h("div", { class: "heading" }, h("h1", {}, title), action), nav);

/** A block with its title beside it. `[title, link]` puts the link with the title. */
export const section = (head, ...children) => {
  const inside = nodes(children);
  const [title, more] = [head].flat();
  const name = h("h2", {}, title);
  return inside.length > 0 && h("section", { class: "part", key: title }, more ? h("header", {}, name, more) : name, h("div", {}, inside));
};

export const facts = (pairs) => {
  const known = pairs.filter(([, value]) => nodes([value]).length);
  return known.length > 0 && h("dl", { class: "facts" }, known.map(([name, value]) =>
    h("div", { key: name }, h("dt", {}, name), h("dd", {}, value))));
};

export const empty = (title, ...actions) =>
  h("div", { class: "empty" }, crab(128, 128),
    h("p", {}, title), actions);

/** What a cell says when there is nothing: a narrow screen leaves it out. */
export const none = () => h("span", { class: "none soft" }, "-");

/** Rows with named columns. `rows` are `{key, href?, cells}`; phones show each row as a small card. */
export function table(columns, rows) {
  return h("div", { class: "scroll" }, h("table", {}, h("thead", {}, h("tr", {}, columns.map((c) => h("th", { scope: "col" }, c || h("span", { class: "sr" }, t("actions")))))),
    h("tbody", {}, rows.map((row) => h("tr", { key: row.key, class: row.class },
      row.cells.map((cell, i) => {
        const named = cell?.class && "inside" in cell;
        const inside = nodes([named ? cell.inside : cell]);
        const label = i > 0 && inside.length > 0 && columns[i];
        return h("td", { class: named ? cell.class : null, "data-label": label || null }, row.href && i === 0 ? h("a", { class: "row-link", href: row.href }, inside) : inside);
      }))))));
}

/** Tabs that are links. `items` are `[href, label, current]`. */
export const tabs = (label, items) =>
  h("nav", { class: "tabs", "aria-label": label, after: slide("[aria-current]") }, slider(), items.map(([href, text, current]) =>
    h("a", { key: text, href, "aria-current": current ? "page" : null }, text)));

/** The state of one or more reads: `show` runs once all have data. */
export function loaded(reads, show) {
  const list = [reads].flat();
  const failed = list.find((read) => read.error && read.data === undefined);
  if (failed) return failure(failed.error, () => Promise.all(list.map((read) => read.reload())));
  if (list.some((read) => read.data === undefined)) return h("div", { class: "waiting", "aria-label": t("loading") }, h("i"), h("i"), h("i"));
  const stale = list.find((read) => read.error);
  return [stale && h("p", { class: "stale", role: "status", key: "stale" }, t("stale")), show(...list.map((read) => read.data))];
}

export function failure(error, retry) {
  const report = () => import("./report.js").then((m) => m.openReport({ notice: `${error.status} ${error.code}` }));
  return h("div", { class: "empty", role: "alert" }, h("p", {}, errorText(error)),
    h("div", { class: "actions" }, button(t("retry"), retry, { kind: "main" }), button(t("report"), report, { kind: "quiet" })));
}

export const notFound = (text = t("notfound")) => empty(text, link(t("nav.overview"), "/"));

/** Runs a write, then reloads the reads it changed and says so. */
export async function save(write, done, ...prefixes) {
  const answer = await write;
  await changed(...prefixes);
  if (done) toast(done);
  return answer;
}
