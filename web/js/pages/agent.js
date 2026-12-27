// One agent: what it is, what it may do, how messages reach it.

import { del, patch, path, post, put, query } from "../api.js";
import { h } from "../dom.js";
import { arrow, t } from "../i18n.js";
import { safeClaim } from "../links.js";
import { mailbox, titled } from "../names.js";
import { TARGETS } from "../modes.js";
import { remark, sentence } from "../sentences.js";
import { any, bool, list, maybe, num, shape, str } from "../shape.js";
import {
  avatar, button, choice, code, confirm, dialog, facts, field, form, formDialog, heading, input, lamp, link, loaded, notFound,
  platformName, project, registrant, save, section, select, time, toast, toggle,
} from "../ui.js";
import { AGENTS, removeAgent, removeRoutine, routineState } from "./agents.js";
import { writer } from "../write.js";
import { PROJECTS, revokeKey } from "./tokens.js";

const DETAIL = shape({
  kind: str, agent: shape({}), keys: list(shape({ id: str, agent: str, project: maybe(str) })), routines: list(shape({ name: str })),
  audit: list(shape({ id: num, at: str, action: str })),
  routes: list(shape({ id: any, agent: maybe(str), project: maybe(str), target: shape({ name: maybe(str) }) })),
  memory: shape({ recall: str, save: str }),
  fire_caps: maybe(shape({ burst: maybe(shape({ count: num, window_seconds: num })), daily: maybe(num) })),
});
const ACCESS = shape({
  agent: str, scopes: maybe(list(str)), tools: maybe(list(str)), targets: maybe(list(str)), source: maybe(any),
  owner_access: maybe(bool), owner_access_source: maybe(str), owner_access_applies: maybe(bool),
});
const LIMITS = ["scopes", "tools", "targets"];
const TOUCHED = ["/api/agents", "/api/board", "/api/targets"];
const CAP = 2147483647;

const block = (row) => (row.block ? { block: row.block } : {});
const words = (text) => text.split(/[\s,]+/).filter(Boolean);

/** Address of the detail for an id of the page: `<kind>:<block>:<id>`, `key:<id>` or a bare name. */
function address(id) {
  const [kind, ...rest] = id.split(":");
  if (!rest.length) return path`/api/agents/${id}`;
  if (["key", "mailbox"].includes(kind)) return query("/api/agents/detail", { kind, id: rest.join(":") });
  return query("/api/agents/detail", { kind, block: rest[0], id: rest.slice(1).join(":") });
}

/** Where a message to it goes. */
function mailTo(id, row) {
  if (row.agent) return `agent:${row.agent}`;
  const [kind, block, ...rest] = id.split(":");
  return ["routine", "captain", "dot"].includes(kind) ? [block, kind, ...rest].join(":") : null;
}

/** The app behind an agent, for its picture. */
function appOf(kind, row) {
  if (kind === "dot") return "dots";
  return kind === "routine" ? platformName(row.kind ?? row.block) : row.client;
}

function stateOf(kind, row, keys) {
  if (kind === "routine") return routineState(row.status);
  if (kind === "captain" || kind === "dot") return row.online ? "on" : "off";
  if (row.last_used_at || keys.some((key) => key.last_used_at)) return "on";
  // Nothing is noted about the use of a key in the server's settings.
  return kind === "mailbox" && !keys.length ? "unknown" : "off";
}

// ---- Dialogs ----

const rename = (page, name) => formDialog(t("rename"),
  field(t("name"), input("name", { value: titled(name), required: true, maxlength: 100, autofocus: true })), t("rename"), async (v) => {
    const done = await save(post(path`/api/agents/${name}/rename`, { name: mailbox(v.name) }), t("saved"), ...TOUCHED, "/api/tokens");
    page.go(`/agents/${encodeURIComponent(done?.agent ?? done?.new ?? mailbox(v.name))}`, { replace: true });
  });

const addAlias = (target) => formDialog(t("alias.add"),
  field(t("alias"), input("alias", { required: true, maxlength: 40, pattern: "[A-Za-z0-9][A-Za-z0-9\\-]*", "data-rule": t("field.alias"), autofocus: true })), t("add"),
  (v) => save(post("/api/aliases", { alias: v.alias.trim().toLowerCase(), target }), t("saved"), ...TOUCHED));

async function removeAlias(alias) {
  if (await confirm(t("alias.remove.ask", { name: alias }), t("remove"))) {
    await save(del(path`/api/aliases/${alias}`), t("removed"), ...TOUCHED);
  }
}

function addRoute(page, agent, own) {
  const targets = page.read("/api/targets", { shape: TARGETS, stale: 60_000 });
  const projects = page.read("/api/projects", { shape: PROJECTS, stale: 60_000 });
  return Promise.all([targets.data ?? targets.reload(), projects.data ?? projects.reload()]).then(() => {
    const failed = targets.error ?? projects.error;
    if (!targets.data || !projects.data) throw failed;
    const rows = targets.data.targets;
    const choices = [["", t("choose")], ...rows.map((x) => [x.address, `${titled(x.name)} · ${x.kind}`])];
    return formDialog(t("route.add"), [
      field(t("route.from"), input("agent", { value: agent ?? "", placeholder: t("route.any") })),
      field(t("project"), h("select", { name: "project" }, h("option", { value: "" }, t("all")),
        projects.data.projects.map((p) => h("option", { value: p.slug }, p.name || p.slug)))),
      field(t("route.to"), select(choices, rows.some((x) => x.address === own) ? own : "", null, { name: "to", required: true })),
    ], t("add"), (v) => {
      const to = rows.find((x) => x.address === v.to);
      const destination = to.block === "agents" || to.address.startsWith("agent:") ? "agent" : to.block;
      const body = { destination, agent: v.agent.trim() || null, project: v.project || null, target: { [to.kind]: to.id } };
      return save(post("/api/routes", body), t("saved"), ...TOUCHED);
    });
  });
}

async function removeRoutes(routes, question) {
  if (!(await confirm(question, t("remove")))) return;
  const done = await Promise.allSettled(routes.map((route) => del(path`/api/routes/${route.id}`)));
  const failed = done.find((x) => x.status === "rejected");
  await save(null, failed ? null : t("removed"), ...TOUCHED);
  if (failed) throw failed.reason;
}

/** Shows a new code or secret once, then offers to revoke the key it replaces. */
async function changeAccess(page, key) {
  const { projects } = page.read("/api/projects", { shape: PROJECTS, stale: 60_000 }).data ?? { projects: [] };
  const made = await formDialog(t("key.change"), field(t("project"), h("select", { name: "project" },
    h("option", { value: "" }, t("all")), projects.map((p) => h("option", { value: p.slug, selected: p.slug === key.project }, p.name || p.slug)))),
  t("key.make"), (v) => post("/api/pairing/codes", { agent: key.agent, project: v.project || null, client: null }));
  if (!made) return;
  const old = await dialog(t("key.new"), (close) => [
    made.code ? code(made.code) : made.secret && h("p", {}, t("key.delivered", { name: made.secret })),
    made.code && h("p", { class: "soft" }, t("key.once")),
    h("div", { class: "actions" }, button(t("key.revoke.old"), () => close(true), { kind: "danger" }), button(t("key.keep"), () => close(false), { kind: "quiet" })),
  ]);
  if (old) await revokeKey(key.id, key.agent);
}

// ---- Sections ----

/** Opens the private page for the address and the secret that the webhook lacks. */
async function webhook(row) {
  const { link: made } = await post(query(path`/api/grok-routines/${row.name}/webhook`, block(row)));
  const page = safeClaim(new URL(made, location.origin).href);
  if (page) location.assign(page);
}

const setVisibility = (row) => (visibility) =>
  save(post("/api/visibility", { resource: row.visibility_resource, visibility }), t("saved"), ...TOUCHED)
    .catch((error) => toast(error.detail ?? t("error.visibility_not_saved"), { bad: true }));

function visibility(row) {
  if (!row.visibility_resource) return null;
  const custom = Array.isArray(row.visibility);
  return section(t("visibility"), custom ? h("p", {}, row.visibility.join(", "))
    : choice(t("visibility"), [["private", t("visibility.private")], ["shared", t("visibility.shared")]], row.visibility, setVisibility(row)));
}

function memoryLevels(agent, memory) {
  const pick = (name, values) => h("div", { class: "field" }, h("span", { class: "label" }, t(`memory.${name}`)),
    choice(t(`memory.${name}`), values.map((v) => [v, t(`level.${v}`)]), memory[name], (value) =>
      save(patch("/api/agents/memory", { agent, [name]: value }), t("saved"), "/api/agents").catch(() => toast(t("error.request_failed"), { bad: true }))));
  return section(t("nav.memory"), pick("recall", ["always", "proactive", "lazy"]), pick("save", ["proactive", "on-request", "off"]));
}

function fireCaps(row, caps) {
  const cap = (name, value) => input(name, { type: "number", min: 1, max: CAP, inputmode: "numeric", value: value ?? "", placeholder: t("unlimited") });
  const read = (text) => (text === "" ? null : Number(text));
  return section(t("caps"), form(h("div", { class: "pair" },
    field(caps.burst ? t("caps.burst", { count: Math.round(caps.burst.window_seconds / 60) }) : t("caps.burst.any"), cap("burst", caps.burst?.count)),
    field(t("caps.daily"), cap("daily", caps.daily))), t("save"), (v) =>
    save(put(query(path`/api/agents/${row.name}/fire-caps`, block(row)), { burst_count: read(v.burst), daily: read(v.daily) }), t("saved"), "/api/agents")));
}

function policy(page, agent) {
  const address = path`/api/agents/${agent}/access`;
  const read = page.read(address, { shape: ACCESS, stale: 60_000 });
  if (read.error?.status === 400 && !read.data) return null;
  return section(t("access"), loaded(read, (access) => {
    const fixed = (name) => access.source?.[name] === "config";
    const line = (name) => field(t(`access.${name}`), h("textarea", {
      name, rows: 1, value: (access[name] ?? []).join(", "), disabled: fixed(name), placeholder: t("access.any"), spellcheck: "false",
    }), fixed(name) && t("fixed"));
    const submit = (v) => {
      const change = {};
      for (const name of LIMITS.filter((n) => !fixed(n))) {
        const wanted = words(v[name] ?? "");
        if (String(wanted) !== String(access[name] ?? [])) change[name] = wanted.length ? wanted : null;
      }
      return Object.keys(change).length ? save(put(address, change), t("saved"), "/api/agents") : toast(t("unchanged"));
    };
    return [
      access.owner_access_applies && h("div", { class: "field" }, toggle(t("access.owner"), access.owner_access, async (on) => {
        const text = on && t("access.owner.ask");
        if (on && !(await confirm(t("access.owner"), t("access.allow"), text))) return;
        await save(put(address, { owner_access: on }), t("saved"), "/api/agents");
      }, { disabled: access.owner_access_source === "config" })),
      form(LIMITS.map(line), t("save"), submit),
    ];
  }));
}

const routeLine = (route) => h("li", { key: route.id }, h("div", {},
  h("span", {}, h("b", {}, titled(route.agent) ?? t("route.any")), arrow(), h("b", {}, titled(route.target.name) ?? route.target.id)), project(route.project),
  button(t("remove"), () => removeRoutes([route], t("route.remove.ask")), { kind: "danger small" })));

const keyLine = (page) => (key) => h("li", { key: key.id }, h("div", {},
  h("code", {}, key.id), project(key.project), h("small", {}, key.client), time(key.last_used_at ?? key.created_at),
  button(t("key.change"), () => changeAccess(page, key), { kind: "small" }),
  button(t("tokens.revoke"), () => revokeKey(key.id, key.agent), { kind: "danger small" })));

function details(page, data) {
  const { kind, agent: row, keys, routes } = data;
  const mailbox = row.agent ?? null;
  const target = row.address ?? (mailbox && `agent:${mailbox}`);
  const aliases = row.aliases ?? [];
  const state = stateOf(kind, row, keys);
  return [
    h("div", { class: "runtime" }, lamp(state, undefined, { words: true }), target && code(target, t("copy.address"))),
    facts([
      [t("kind"), t(`kind.${"client" in row ? "client" : kind}`)], [t("block"), row.block && platformName(row.block)], [t("project"), project(row.project)],
      [t("project.fact.claude"), row.claude_project], [t("agent.test"), kind === "routine" && row.status],
      [t("registrant"), registrant(row.registrant)], [t("project.fact.created"), time(row.created_at)],
      [t("seen"), time(row.last_seen_at ?? row.last_used_at)],
    ]),
    kind === "routine" && /^(missing|invalid) webhook/.test(row.status ?? "") && h("div", { class: "actions" }, button(t("routine.webhook"), () => webhook(row), { kind: "main" })),
    section(t("routes"), routes.length > 0 && h("ul", { class: "rows" }, routes.map(routeLine)), h("div", { class: "actions" },
      button(t("route.add"), () => addRoute(page, null, target), { icon: "plus" }),
      kind === "captain" && routes.length > 1 && button(t("route.remove.all"), () => removeRoutes(routes, t("route.remove.all.ask")), { kind: "danger" }))),
    section(t("keys"), keys.length > 0 && h("ul", { class: "rows" }, keys.map(keyLine(page)))),
    target && section(t("aliases"), h("div", { class: "chips" }, aliases.map((alias) => h("span", { class: "chip", key: alias }, alias,
      h("button", { type: "button", "aria-label": `${t("remove")}: ${alias}`, onclick: () => removeAlias(alias).catch(() => toast(t("error.request_failed"), { bad: true })) }, "×"))),
    button(t("alias.add"), () => addAlias(target), { icon: "plus" }))),
    visibility(row),
    mailbox && memoryLevels(mailbox, data.memory),
    data.fire_caps && fireCaps(row, data.fire_caps),
    mailbox && policy(page, mailbox),
    section(t("history"), data.audit.length > 0 && h("ul", { class: "rows" }, data.audit.slice(0, 20).map((entry) =>
      h("li", { key: entry.id }, h("div", {}, h("span", {}, sentence(entry)), h("small", {}, remark(entry)), time(entry.at)))))),
    kind === "routine" && row.source !== "config" && !row.primary && !/grok/.test(`${row.kind} ${row.block}`) && h("div", { class: "actions" },
      button(t("routine.primary"), () => save(post(query(path`/api/routines/${row.name}/primary`, block(row))), t("saved"), ...TOUCHED))),
  ];
}

function pending(page, name) {
  return loaded(page.read("/api/agents", { shape: AGENTS }), (data) => {
    const row = data.pending_claims.find((x) => x.name === name);
    if (!row) return notFound(t("agents.unknown"));
    const claim = /^\/routines\/claim\/owner\/[a-f0-9]{32}$/.test(row.claim_url ?? "");
    return [
      facts([[t("kind"), t("kind.pending")], [t("project"), project(row.project)], [t("registrant"), registrant(row.registrant)],
        [t("project.fact.created"), time(row.created_at)], [t("tokens.expires"), time(row.expires_at)]]),
      claim && h("div", { class: "actions" }, link(t("claim"), row.claim_url, "main")),
    ];
  });
}

/** What removes the agent, if it can be removed here. */
function removal(page, data) {
  const { kind, agent: row, keys } = data ?? {};
  if (kind === "routine") return row.source !== "config" && (() => removeRoutine(row, page));
  return (kind === "key" || (kind === "mailbox" && ("client" in row || keys.length > 0))) && (() => removeAgent(row.agent, page));
}

export default (page) => {
  const [id] = page.args;
  if (id.startsWith("pending:")) {
    const name = id.slice(8);
    page.title = titled(name);
    return () => [heading(page.title), pending(page, name)];
  }
  const read = page.read(address(id), { shape: DETAIL, retry: false });
  page.read("/api/projects", { shape: PROJECTS, stale: 60_000 });
  return () => {
    if ([400, 404].includes(read.error?.status) && !read.data) return notFound(t("agents.unknown"));
    const row = read.data?.agent ?? {};
    const name = row.name ?? row.agent ?? id.split(":").at(-1);
    page.title = titled(name);
    const gone = removal(page, read.data);
    const to = mailTo(id, row);
    return [
      heading([avatar(name, row.avatar_url, "agent", appOf(read.data?.kind, row)), page.title],
        h("div", { class: "actions" }, to && writer(page, { to }), row.agent && read.data.kind !== "routine" && button(t("rename"), () => rename(page, row.agent), { kind: "quiet" }), gone && button(t("remove"), gone, { kind: "danger" }))),
      loaded(read, (data) => details(page, data)),
    ];
  };
};
