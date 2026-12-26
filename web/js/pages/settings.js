// How this instance looks, who may sign in, and what it is connected to.

import { forgetSession, getSession, path, post } from "../api.js";
import { h } from "../dom.js";
import { NAMES, available, choose, current, duration, t } from "../i18n.js";
import { passkeys } from "../passkeys.js";
import { any, bool, list, maybe, num, shape, str } from "../shape.js";
import {
  PLATFORMS, avatar, button, choice, code, confirm, facts, field, form, heading, input, lamp, link, loaded, outside, platformName, save,
  section, select, toast,
} from "../ui.js";

const SETTINGS = shape({
  version: str, mcp_url: maybe(str), deploy_platform: maybe(str), public_url: maybe(str), data_dir: maybe(str),
  owner_key_masked: maybe(str), host: maybe(str), uptime_seconds: num,
});
const COMPANIONS = shape({ companions: list(shape({ id: str, name: maybe(str), platform: maybe(str), online: bool, capabilities: list(any) })) });
const FILES = shape({ max_bundle_bytes: num, max_file_bytes: num, max_files: num, retention_days: num, url_ttl_seconds: num });
export const CONNECTION = { platform: str, state: str, block: maybe(str), details: maybe(any) };
const MIB = 1024 * 1024;
const COMMANDS = ["crabwire up", "crabwire status", "crabwire log"];
const README = "https://github.com/SASUKE40/crabwire#";
/** Part of the README for how this instance was started. */
const GUIDES = { compose: "on-your-own-machine", local: "on-your-own-machine" };

export const connectionLamp = (state) => ({ connected: "on", not_configured: "off" })[state] ?? "fault";

function appearance(page) {
  const { crabwireTheme: theme } = window;
  const pick = (value) => { theme.set(value); page.redraw(); };
  const speak = async (tag) => {
    await choose(tag);
    dispatchEvent(new Event("crabwire-locale"));
    await post("/api/settings/locale", { locale: tag }).catch(() => toast(t("error.request_failed"), { bad: true }));
  };
  return section(t("appearance"), choice(t("theme"), ["system", "light", "dark"].map((v) => [v, t(`theme.${v}`)]), theme.get(), pick),
    available.length > 1 && field(t("language"), select(available.map((tag) => [tag, NAMES[tag]]), current(), speak, { id: "language" })));
}

export const connections = (page) => h("ul", { class: "rows" }, PLATFORMS.map((platform) => {
  const { data, error } = page.read(`/api/connections/${platform}`, { shape: shape(CONNECTION), stale: 60_000 });
  const state = data?.state;
  return h("li", { key: platform }, h("a", { href: `/connections/${platform}` }, h("span", { class: "pick" }, avatar(platform), h("b", {}, platformName(platform))),
    state && lamp(connectionLamp(state), t(`connection.${state}`), { words: true }), error && !data && lamp("fault", t("error.request_failed"), { words: true })));
}));

// ---- Companions ----

const removeCompanion = (companion) => async () => {
  if (!(await confirm(t("companion.revoke.ask", { name: companion.name || companion.id }), t("tokens.revoke")))) return;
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

// ---- Files ----

function files(page) {
  const { data } = page.read("/api/settings/files", { shape: FILES, stale: 60_000 });
  if (!data) return null;
  const amount = (name, max, value, min = 1) => field(t(`files.${name}`), input(name, { type: "number", inputmode: "numeric", required: true, min, max, value }));
  const submit = (v) => {
    const wanted = Object.fromEntries(Object.entries(v).map(([name, text]) => [name, Number(text) * (name.endsWith("bytes") ? MIB : 1)]));
    const change = Object.fromEntries(Object.entries(wanted).filter(([name, value]) => value !== data[name]));
    if (!Object.keys(change).length) return toast(t("unchanged"));
    return save(post("/api/settings/files", change), t("saved"), "/api/settings/files");
  };
  return section(t("files"), form(h("div", { class: "pair" },
    amount("max_file_bytes", 20000, Math.round(data.max_file_bytes / MIB)), amount("max_bundle_bytes", 20000, Math.round(data.max_bundle_bytes / MIB)),
    amount("max_files", 100000, data.max_files), amount("retention_days", 3650, data.retention_days),
    amount("url_ttl_seconds", 3600, data.url_ttl_seconds, 30)), t("save"), submit));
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
  const themed = () => page.redraw();
  addEventListener("crabwire-theme", themed);
  page.onEnd(() => removeEventListener("crabwire-theme", themed));
  const draft = page.params.get("report");
  const report = (options) => import("../report.js").then((m) => m.openReport(options));
  if (draft !== null) {
    history.replaceState(history.state, "", "/settings");
    report({ draft });
  }
  return () => [
    heading(t("nav.settings")),
    appearance(page),
    section(t("connections"), connections(page)),
    devices(),
    passkeys(page),
    files(page),
    section(t("instance"), loaded(page.read("/api/settings", { shape: SETTINGS }), (s) => [
      facts([[t("version"), s.version], [t("host"), s.host], [t("uptime"), duration(s.uptime_seconds)], [t("address"), s.public_url],
        [t("data"), s.data_dir && h("code", {}, s.data_dir)], [t("owner.key"), s.owner_key_masked]]),
      s.mcp_url && code(s.mcp_url, t("copy.address")), outside(t("guide"), README + (GUIDES[s.deploy_platform] ?? "start")),
    ])),
    section(t("commands"), COMMANDS.map((command) => code(command))),
    section(t("session"), h("div", { class: "actions" },
      session?.via === "access" ? link(t("signout"), "/cdn-cgi/access/logout") : button(t("signout"), signOut),
      button(t("report"), () => report({}), { kind: "quiet" }))),
  ];
};
