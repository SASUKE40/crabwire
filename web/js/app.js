// Start, navigation and the frame around every page.

import { get, getSession, outdated, watch } from "./api.js";
import { crab } from "./crab.js";
import { h, patch } from "./dom.js";
import { number, start, t } from "./i18n.js";
import { icon } from "./icons.js";
import { num, shape } from "./shape.js";
import { mountTips } from "./tips.js";
import { dialog, mountToasts, notFound, refreshTimes, slide, slider, uid } from "./ui.js";
import agent from "./pages/agent.js";
import agents from "./pages/agents.js";
import audit from "./pages/audit.js";
import connection from "./pages/connection.js";
import inbox from "./pages/inbox.js";
import memory from "./pages/memory.js";
import overview from "./pages/overview.js";
import project from "./pages/project.js";
import projects from "./pages/projects.js";
import settings from "./pages/settings.js";

const SECTIONS = [
  ["/", "overview"], ["/agents", "agents"], ["/projects", "projects"], ["/inbox", "inbox"], ["/memory", "memory"],
  ["/audit", "audit"], ["/settings", "settings"],
];
const ON_PHONES = 4;

/** Page of a path: section for the menu, view, arguments, and whether one view serves all paths of the section. */
const ROUTES = [
  [/^\/$/, "overview", overview],
  [/^\/agents\/?$/, "agents", agents],
  [/^\/agents\/([^/]+)\/?$/, "agents", agent],
  [/^\/projects\/?$/, "projects", projects],
  [/^\/projects\/([^/]+)\/?$/, "projects", project],
  [/^\/inbox(?:\/([^/]+))?\/?$/, "inbox", inbox, true],
  [/^\/memory\/?$/, "memory", memory],
  [/^\/audit\/?$/, "audit", audit],
  [/^\/settings\/?$/, "settings", settings],
  [/^\/connections\/([^/]+)\/?$/, "settings", connection],
];
/** Pages that are part of another one now. */
const MOVED = { "/tokens": "/agents", "/about": "/settings?view=about" };

function match(pathname) {
  for (const [pattern, section, view, shared] of ROUTES) {
    const found = pattern.exec(pathname);
    if (!found) continue;
    try {
      return { section, view, args: found.slice(1).map((a) => a && decodeURIComponent(a)), id: shared ? section : pathname };
    } catch {
      break;
    }
  }
  const section = SECTIONS.find(([href]) => href !== "/" && pathname.startsWith(`${href}/`))?.[1];
  return { section, view: () => () => notFound(), args: [], id: pathname };
}

const main = h("main", { id: "main", tabindex: "-1" });
let page = null;

/** What a page gets: its arguments and query, live reads, and a way to ask for a redraw. */
/** Id of the part to scroll to. */
let aim = null;

class Page {
  constructor(route) {
    this.id = route.id;
    this.section = route.section;
    this.args = route.args;
    this.reads = new Map();
    this.endings = [];
    this.host = h("div", { class: `page ${route.section ?? ""}`, "data-place": route.section });
    this.title = null;
    this.view = route.view(this);
  }

  get params() {
    return new URLSearchParams(location.search);
  }

  /** The live answer of an address; the page is drawn again whenever it changes. One that was asked for while drawing
   *  ends with the first drawing that does not ask again. */
  read(address, options) {
    const key = `${address} ${options?.every ?? 0}`;
    let entry = this.reads.get(key);
    if (!entry) {
      entry = { live: watch(address, () => this.redraw(), options), lasting: !this.used };
      this.reads.set(key, entry);
    }
    this.used?.add(key);
    return entry.live;
  }

  dropReads(wanted) {
    for (const [key, entry] of this.reads) {
      if (wanted(key, entry)) continue;
      entry.live.stop();
      this.reads.delete(key);
    }
  }

  go(href, options) {
    go(href, options);
  }

  onEnd(run) {
    this.endings.push(run);
  }

  redraw() {
    if (this.queued || page !== this) return;
    this.queued = true;
    queueMicrotask(() => {
      this.queued = false;
      if (page === this) this.draw();
    });
  }

  draw() {
    const used = this.used = new Set();
    const children = this.view();
    this.used = null;
    this.dropReads((key, entry) => entry.lasting || used.has(key));
    patch(this.host, children);
    tintBrowser();
    const goal = aim && document.getElementById(aim);
    if (goal) {
      goal.scrollIntoView();
      aim = null;
    }
    document.title = `${this.title ?? t(this.section ? `nav.${this.section}` : "notfound")} | Crabwire`;
  }

  end() {
    this.dropReads(() => false);
    for (const run of this.endings) run();
  }
}

/** The bar of a phone's browser takes the colour at the top of the page. */
function tintBrowser() {
  const top = [...document.querySelectorAll(".page .content .thread, .side, .band")].find((el) => el.offsetWidth);
  const { backgroundColor } = getComputedStyle(top ?? document.body);
  for (const meta of document.querySelectorAll("meta[name=theme-color]")) meta.content = backgroundColor;
}

// ---- Navigation ----

const keepScroll = () => history.replaceState({ ...history.state, scroll: scrollY }, "");

/** Something was typed or pressed on this page, which starting over could lose. */
let touched = false;

function startOver() {
  if (!touched && !document.hidden && !document.querySelector("dialog[open]") && outdated()) location.reload();
}

function go(href, { replace = false } = {}) {
  if (!replace && outdated()) return location.assign(href);
  if (!replace) keepScroll();
  history[replace ? "replaceState" : "pushState"](replace ? history.state : {}, "", href);
  arrive(!replace);
}

function arrive(fresh) {
  const place = MOVED[location.pathname.replace(/\/$/, "")];
  if (place) history.replaceState(history.state, "", place);
  const route = match(location.pathname);
  const first = !page;
  touched = false;
  const moved = !page || page.id !== route.id;
  if (moved) {
    page?.end();
    page = new Page(route);
    main.replaceChildren(page.host);
  } else page.args = route.args;
  // The part may come with the data only.
  aim = fresh ? location.hash.slice(1) : null;
  page.draw();
  drawRail();
  if (!fresh) return scrollTo(0, history.state?.scroll ?? 0);
  if (moved && !location.hash) scrollTo(0, 0);
  if (moved && !first) main.focus({ preventScroll: true });
}

const MINE = /^\/($|(projects|agents|tokens|inbox|memory|audit|settings|about|connections)(\/|$))/;

function followLink(event) {
  const a = event.target.closest?.("a[href]");
  const plain = event.button === 0 && !(event.metaKey || event.ctrlKey || event.shiftKey || event.altKey);
  if (!a || !plain || event.defaultPrevented || a.target || a.hasAttribute("download")) return;
  const url = new URL(a.href);
  if (url.origin !== location.origin || !MINE.test(url.pathname)) return;
  event.preventDefault();
  a.closest("dialog")?.close();
  if (url.href !== location.href) go(url.href);
}

// ---- Frame ----

const rail = h("nav", { class: "rail" });
const settle = slide("[aria-current]");
let counts;

/** How many conversations are unread or wait for a decision. */
function news() {
  const count = (counts?.data?.unread ?? 0) + (counts?.data?.waiting ?? 0);
  return count > 0 && h("b", { class: "count", key: "count" }, h("span", { class: "sr" }, `${t("inbox.unread")}: `), count > 99 ? `${number(99)}+` : number(count));
}

function drawRail() {
  const item = ([href, name], i) =>
    h("a", { href, key: name, class: i < ON_PHONES ? "" : "later", "data-place": name, "aria-current": page.section === name ? "page" : null },
      h("i", { class: "jack" }), i < ON_PHONES && icon(name), h("span", {}, t(`nav.${name}`)), name === "inbox" && news());
  const later = SECTIONS.slice(ON_PHONES).some(([, name]) => name === page.section);
  rail.setAttribute("aria-label", t("nav.label"));
  // Dialogs and toasts are of the place they were opened in.
  document.body.dataset.place = rail.dataset.place = page.section ?? "";
  patch(rail, [
    slider(),
    h("a", { class: "mark", href: "/", "aria-label": "Crabwire", key: "mark" },
      crab(48, 39)),
    SECTIONS.map(item),
    h("button", { type: "button", class: "more", key: "more", onclick: openMore, "aria-current": later ? "page" : null,
      "aria-haspopup": "dialog" }, icon("more"), h("span", {}, t("nav.more"))),
  ]);
  settle(rail);
}

/** The sections that do not fit on a phone. Closes on a choice, a tap outside, Escape or a swipe down. */
function openMore() {
  let from = null;
  dialog(t("nav.more"), (close) => h("ul", {
    class: "sheet",
    ontouchstart: (event) => { from = event.touches[0].clientY; },
    ontouchend: (event) => { if (from !== null && event.changedTouches[0].clientY - from > 60) close(); },
  }, SECTIONS.slice(ON_PHONES).map(([href, name]) =>
    h("li", {}, h("a", { href, "data-place": name, "aria-current": page.section === name ? "page" : null }, t(`nav.${name}`))))), { kind: "bottom" });
}

/** The command menu: every section and project, filtered while typing. */
async function openMenu() {
  if (document.querySelector("dialog[open]")) return;
  const listId = uid();
  let [text, at, projects] = ["", 0, []];
  const all = () => [
    ...SECTIONS.map(([href, name]) => ({ href, label: t(`nav.${name}`) })),
    ...projects.map((p) => ({ href: `/projects/${encodeURIComponent(p.slug)}`, label: p.name || p.slug, note: p.slug })),
  ];
  const hits = () => all().filter((i) => `${i.label} ${i.note ?? ""}`.toLowerCase().includes(text.trim().toLowerCase()));
  let redraw;
  const open = dialog(t("jump"), (_, draw) => {
    redraw = draw;
    const found = hits();
    at = Math.min(at, Math.max(0, found.length - 1));
    // At once: the next page takes the focus, which an open dialog would keep.
    const pick = (item) => { document.querySelector("dialog[open]").close(); go(item.href); };
    const keys = (event) => {
      const step = { ArrowDown: 1, ArrowUp: -1 }[event.key];
      if (step && found.length) at = (at + step + found.length) % found.length;
      else if (event.key === "Enter" && found[at]) pick(found[at]);
      else return;
      event.preventDefault();
      draw();
    };
    return [
      h("div", { class: "searchbar" }, icon("search"), h("input", { type: "search", role: "combobox", "aria-expanded": "true", "aria-controls": listId, "aria-label": t("jump"),
        "aria-activedescendant": found.length ? `${listId}-${at}` : null, autocomplete: "off", autofocus: true,
        oninput: (event) => { [text, at] = [event.currentTarget.value, 0]; draw(); }, onkeydown: keys })),
      h("ul", { class: "menu", role: "listbox", id: listId, "aria-label": t("jump") }, found.map((item, i) =>
        h("li", { role: "option", id: `${listId}-${i}`, "aria-selected": String(i === at), onclick: () => pick(item) },
          item.label, item.note && item.note !== item.label && h("small", {}, item.note)))),
      !found.length && h("p", { class: "soft" }, t("nothing")),
    ];
  }, { kind: "jumper" });
  projects = (await get("/api/projects").catch(() => null))?.projects ?? [];
  redraw();
  await open;
}

async function begin() {
  await start();
  const skip = h("a", { class: "skip", href: "#main", onclick: (e) => { e.preventDefault(); main.focus(); } }, t("skip"));
  document.body.replaceChildren(skip, rail, main);
  mountToasts();
  mountTips();
  history.scrollRestoration = "manual";
  document.addEventListener("click", followLink);
  document.addEventListener("input", () => { touched = true; }, true);
  document.addEventListener("click", (event) => { if (event.target.closest?.(".page button")) touched = true; }, true);
  addEventListener("popstate", () => { document.querySelector("dialog[open]")?.close(); arrive(false); });
  addEventListener("keydown", (event) => {
    if ((event.metaKey || event.ctrlKey) && !event.shiftKey && !event.altKey && event.key.toLowerCase() === "k") {
      event.preventDefault();
      openMenu();
    }
  });
  addEventListener("crabwire-locale", () => { skip.textContent = t("skip"); page.draw(); drawRail(); });
  matchMedia("(prefers-color-scheme: dark)").addEventListener("change", tintBrowser);
  addEventListener("crabwire-theme", tintBrowser);
  setInterval(refreshTimes, 30_000);
  getSession().catch(() => {});
  arrive(true);
  counts = watch("/api/inbox/count", () => { drawRail(); startOver(); }, { shape: shape({ unread: num, waiting: num }), every: 30_000 });
}

begin();
