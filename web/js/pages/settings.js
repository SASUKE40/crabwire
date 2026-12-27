// How this instance looks, who may sign in, and what it is connected to.

import { forgetSession, getSession, path, post } from "../api.js";
import { h } from "../dom.js";
import { NAMES, choose, current, duration, t } from "../i18n.js";
import { icon } from "../icons.js";
import { passkeys } from "../passkeys.js";
import { any, bool, list, maybe, num, shape, str } from "../shape.js";
import {
  PLATFORMS, avatar, button, choice, code, confirmRemoval, copier, heading, input, lamp, link, loaded, platformName, run, save,
  section, select, tabs, toast, toggle,
} from "../ui.js";
import { about } from "./about.js";

const SETTINGS = shape({
  mcp_url: maybe(str), public_url: maybe(str), data_dir: maybe(str), owner_key_masked: maybe(str),
});
const COMPANIONS = shape({ companions: list(shape({ id: str, name: maybe(str), platform: maybe(str), online: bool, capabilities: list(any) })) });
const FILES = shape({ max_bundle_bytes: num, max_file_bytes: num, max_files: num, retention_days: num, url_ttl_seconds: num });
export const CONNECTION = { platform: str, state: str, block: maybe(str), details: maybe(any) };
const MIB = 1024 * 1024;
const SYNC = "/api/memory/settings";
const COMMANDS = ["crabwire up", "crabwire status", "crabwire log"];
const GUIDE = "https://github.com/SASUKE40/crabwire#connect-your-agents";

export const connectionLamp = (state) => ({ connected: "on", not_configured: "off" })[state] ?? "fault";

function appearance(page) {
  const { crabwireTheme: theme } = window;
  const pick = (value) => { theme.set(value); page.redraw(); };
  const speak = async (tag) => {
    await choose(tag);
    dispatchEvent(new Event("crabwire-locale"));
    await post("/api/settings/locale", { locale: tag }).catch(() => toast(t("error.request_failed"), { bad: true }));
  };
  return [
    section(t("appearance"), choice(t("theme"), ["system", "light", "dark"].map((v) => [v, t(`theme.${v}`)]), theme.get(), pick)),
    section(t("language"), select(Object.entries(NAMES), current(), speak, { id: "language", "aria-label": t("language") })),
  ];
}

export const connections = (page) => h("ul", { class: "rows" }, PLATFORMS.map((platform) => {
  const { data, error } = page.read(`/api/connections/${platform}`, { shape: shape(CONNECTION), stale: 60_000 });
  const state = data?.state;
  return h("li", { key: platform }, h("a", { href: `/connections/${platform}` }, h("span", { class: "pick" }, avatar(platform), h("b", {}, platformName(platform))),
    state && lamp(connectionLamp(state), t(`connection.${state}`), { words: true }), error && !data && lamp("fault", t("error.request_failed"), { words: true })));
}));

// ---- Companions ----

const removeCompanion = (companion) => async () => {
  if (!(await confirmRemoval(t("companion.revoke.ask", { name: companion.name || companion.id }), t("tokens.revoke")))) return;
  await save(post(path`/api/companions/${companion.id}/revoke`), t("tokens.revoked"), "/api/companions");
};

function companions(page) {
  let made = null;
  const pair = async () => {
    const got = await post("/pairing/companion");
    made = { code: got.code, until: Date.now() + got.expires_in_s * 1000 };
    page.redraw();
  };
  const tick = setInterval(() => {
    if (!made) return;
    if (made.until <= Date.now()) made = null;
    page.redraw();
  }, 1000);
  page.onEnd(() => clearInterval(tick));
  return () => {
    const read = page.read("/api/companions", { shape: COMPANIONS, every: 15_000 });
    return section(t("companions"), read.data?.companions.length > 0 && h("ul", { class: "rows" }, read.data.companions.map((c) =>
      h("li", { key: c.id }, h("div", {}, h("b", {}, c.name || c.id), lamp(c.online ? "on" : "off"), h("small", {}, c.platform),
        h("small", { class: "grow" }, c.capabilities.map((x) => (typeof x === "string" ? x : x.name)).join(", ")),
        button(t("tokens.revoke"), removeCompanion(c), { kind: "danger small" }))))),
    made && [code(`crabwire companion connect ${location.origin} --code ${made.code}`), h("p", { class: "small" }, t("companion.expires", { time: duration((made.until - Date.now()) / 1000) }))],
    h("div", { class: "actions" }, button(t("companion.pair"), pair, { icon: "plus" })));
  };
}

// ---- Memory ----

function memory(page) {
  const { data } = page.read(SYNC, { shape: shape({ sync: bool }), stale: 60_000 });
  return section(t("nav.memory"), data && h("ul", { class: "rows" }, h("li", {},
    toggle(t("memory.sync"), data.sync, (on) => save(post(SYNC, { sync: on }), t("saved"), SYNC)))));
}

// ---- Files ----

/** Name, unit, smallest and largest value, and how many of what the server counts are in one unit. */
const AMOUNTS = [
  ["max_file_bytes", "mb", 1, 20_000, MIB], ["max_bundle_bytes", "mb", 1, 20_000, MIB], ["max_files", "files", 1, 100_000, 1],
  ["retention_days", "days", 1, 3650, 1], ["url_ttl_seconds", "seconds", 30, 3600, 1],
];

function files(page) {
  const drafts = new Map();
  const discard = () => { drafts.clear(); page.redraw(); };
  return () => {
    const { data } = page.read("/api/settings/files", { shape: FILES, stale: 60_000 });
    if (!data) return null;
    const saved = Object.fromEntries(AMOUNTS.map(([name, , , , size]) => [name, String(Math.round(data[name] / size))]));
    const changed = AMOUNTS.filter(([name]) => drafts.has(name) && drafts.get(name) !== saved[name]);
    const submit = async () => {
      const change = Object.fromEntries(changed.map(([name, , , , size]) => [name, Number(drafts.get(name)) * size]));
      await save(post("/api/settings/files", change), t("saved"), "/api/settings/files");
      discard();
    };
    const row = ([name, unit, min, max]) => h("li", { key: name }, h("div", {}, h("label", { for: name }, t(`files.${name}`)),
      h("span", { class: "amount" },
        input(name, { id: name, type: "number", inputmode: "numeric", required: true, min, max, value: drafts.get(name) ?? saved[name], "aria-describedby": `${name}-unit`,
          oninput: (event) => { drafts.set(name, event.currentTarget.value); page.redraw(); } }),
        h("span", { id: `${name}-unit` }, t(`unit.${unit}`)))));
    return section(t("files"), h("form", { onsubmit: (event) => {
      event.preventDefault();
      if (changed.length) run(event.currentTarget.querySelector("[type=submit]"), submit);
    } }, h("ul", { class: "rows" }, AMOUNTS.map(row)),
    changed.length > 0 && h("div", { class: "savebar", key: "savebar" }, h("span", { class: "grow" }, t("changes", { count: changed.length })),
      button(t("discard"), discard, { kind: "quiet" }), h("button", { type: "submit", class: "btn main" }, t("save")))));
  };
}

// ---- The page ----

async function signOut() {
  await post("/auth/logout");
  forgetSession();
  location.assign("/login");
}

export default (page) => {
  let session = null;
  getSession().then((info) => { session = info; page.redraw(); }).catch(() => {});
  const devices = companions(page);
  const limits = files(page);
  const themed = () => page.redraw();
  addEventListener("crabwire-theme", themed);
  page.onEnd(() => removeEventListener("crabwire-theme", themed));
  const draft = page.params.get("report");
  const report = (options) => import("../report.js").then((m) => m.openReport(options));
  if (draft !== null) {
    history.replaceState(history.state, "", "/settings");
    report({ draft });
  }
  const version = about(page);
  const general = () => [
    appearance(page),
    section(t("connections"), connections(page)),
    devices(),
    passkeys(page),
    memory(page),
    limits(),
    section(t("instance"), loaded(page.read("/api/settings", { shape: SETTINGS }), (s) => [
      h("ul", { class: "rows" }, [
        [t("address"), s.public_url, true],
        ["MCP", s.mcp_url, true], [t("data"), s.data_dir, true], [t("owner.key"), s.owner_key_masked],
      ].map(([name, value, copy]) => value && h("li", { key: name }, h("div", {}, h("b", {}, name), h("span", { class: "worth" }, h("span", {}, value), copy && copier(value, `${t("copy")}: ${name}`))))),
      h("li", { key: "guide" }, h("a", { href: GUIDE, target: "_blank", rel: "noopener noreferrer" }, h("b", {}, t("guide")), icon("out")))),
    ])),
    section(t("commands"), COMMANDS.map((command) => code(command))),
    section(t("session"), h("div", { class: "actions" },
      session?.via === "access" ? link(t("signout"), "/cdn-cgi/access/logout") : button(t("signout"), signOut))),
  ];
  return () => {
    const last = page.params.get("view") === "about";
    return [
      heading(t("nav.settings"), last && h("div", { class: "actions" }, button(t("report"), () => report({}))),
        tabs(t("nav.settings"), [["/settings", t("settings.general"), !last], ["/settings?view=about", t("nav.about"), last]])),
      last ? version() : general(),
    ];
  };
};
