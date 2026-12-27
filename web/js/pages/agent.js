// One agent: what it is, what it may do, how messages reach it.

import { patch, path, post, put, query } from "../api.js";
import { h } from "../dom.js";
import { t } from "../i18n.js";
import { safeClaim } from "../links.js";
import { mailbox, titled } from "../names.js";
import { split } from "../paged.js";
import { remark, sentence } from "../sentences.js";
import { any, bool, list, maybe, num, shape, str } from "../shape.js";
import {
  avatar, button, choice, code, confirm, dialog, facts, field, form, formDialog, heading, input, lamp, link, loaded, notFound,
  platformName, project, registrant, save, section, time, toast, toggle
} from "../ui.js";
import { AGENTS, removeAgent, removeWebhook, revokeKey, wakeState } from "./agents.js";
import { writer } from "../write.js";

const DETAIL = shape({
  kind: str, agent: shape({}), keys: list(shape({ id: str, agent: str, project: maybe(str) })),
  routines: list(shape({ name: str, block: str, status: maybe(str), last_seen_at: maybe(str),
    fire_caps: maybe(shape({ burst: maybe(shape({ count: num, window_seconds: num })), daily: maybe(num) })) })),
  audit: list(shape({ id: num, at: str, action: str })),
  memory: shape({ recall: str, save: str }),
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
  return ["captain", "dot"].includes(kind) ? [block, kind, ...rest].join(":") : null;
}

/** The app behind an agent, for its picture. */
const appOf = (kind, row, wakes) => (kind === "dot" ? "dots" : row.client ?? (wakes?.length ? platformName(wakes[0].kind ?? wakes[0].block) : null));

function stateOf(kind, row, keys, wakes) {
  if (kind === "captain" || kind === "dot") return row.online ? "on" : "off";
  if (row.last_used_at || keys.some((key) => key.last_used_at)) return "on";
  if (!keys.length && !row.client && wakes.length) return wakeState(wakes[0].status);
  // Nothing is noted about the use of a key in the server's settings.
  return kind === "mailbox" && !keys.length ? "unknown" : "off";
}

// ---- Dialogs ----

const rename = (page, name) => formDialog(t("rename"),
  field(t("name"), input("name", { value: titled(name), required: true, maxlength: 100, autofocus: true })), t("rename"), async (v) => {
    const done = await save(post(path`/api/agents/${name}/rename`, { name: mailbox(v.name) }), t("saved"), ...TOUCHED);
    page.go(`/agents/${encodeURIComponent(done?.agent ?? done?.new ?? mailbox(v.name))}`, { replace: true });
  });

/** Shows a new code or secret once, then offers to revoke the key it replaces. */
async function changeAccess(key) {
  const made = await save(post("/api/pairing/codes", { agent: key.agent, project: null, client: null }), null);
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

/** What wakes the agent when a message arrives. */
const wake = (agent) => (row) => section(t("webhook"),
  h("div", { class: "runtime" }, lamp(wakeState(row.status), undefined, { words: true }), row.status && h("small", {}, row.status), time(row.last_seen_at)),
  h("div", { class: "actions" },
    /^(missing|invalid) webhook/.test(row.status ?? "") && button(t("webhook.add"), () => webhook(row), { kind: "main" }),
    row.source !== "config" && button(t("remove"), () => removeWebhook(row, agent), { kind: "danger" })),
  row.fire_caps && fireCaps(row, row.fire_caps));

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
  return form(h("div", { class: "pair" },
    field(caps.burst ? t("caps.burst", { count: Math.round(caps.burst.window_seconds / 60) }) : t("caps.burst.any"), cap("burst", caps.burst?.count)),
    field(t("caps.daily"), cap("daily", caps.daily))), t("save"), (v) =>
    save(put(query(path`/api/agents/${row.name}/fire-caps`, block(row)), { burst_count: read(v.burst), daily: read(v.daily) }), t("saved"), "/api/agents"));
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

const keyLine = (page) => (key) => h("li", { key: key.id }, h("div", {},
  h("code", {}, key.id), project(key.project), h("small", {}, key.client), time(key.last_used_at ?? key.created_at),
  button(t("key.change"), () => changeAccess(key), { kind: "small" }),
  button(t("tokens.revoke"), () => revokeKey(key.id, key.agent), { kind: "danger small" })));

function details(page, data) {
  const { agent: row, keys, routines: wakes } = data;
  // One that is known only by its webhook is an agent like the others.
  const only = data.kind === "routine";
  const kind = only ? "mailbox" : data.kind;
  const mailbox = row.agent ?? null;
  const target = (!only && row.address) || (mailbox && `agent:${mailbox}`);
  const state = stateOf(kind, row, keys, wakes);
  const [events, more] = split(page, "history", data.audit);
  return [
    h("div", { class: "runtime" }, lamp(state, undefined, { words: true }), target && code(target, t("copy.address"))),
    facts([
      [t("kind"), t(`kind.${"client" in row ? "client" : kind}`)], [t("block"), !only && row.block && platformName(row.block)], [t("project"), project(row.project)],
      [t("project.fact.claude"), row.claude_project],
      [t("registrant"), registrant(row.registrant)], [t("project.fact.created"), time(row.created_at)],
      [t("seen"), time(row.last_seen_at ?? row.last_used_at)],
    ]),
    wakes.map(wake(mailbox)),
    section(t("keys"), keys.length > 0 && h("ul", { class: "rows" }, keys.map(keyLine(page)))),
    visibility(row),
    mailbox && memoryLevels(mailbox, data.memory),
    mailbox && policy(page, mailbox),
    section(t("history"), events.length > 0 && [h("ul", { class: "rows" }, events.map((entry) =>
      h("li", { key: entry.id }, h("div", {}, h("span", {}, sentence(entry)), h("small", {}, remark(entry)), time(entry.at))))), more]),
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
  return () => {
    // An old address of what wakes an agent leads to the agent.
    if (id.startsWith("routine:") && read.data?.agent.agent) {
      queueMicrotask(() => page.go(`/agents/${encodeURIComponent(read.data.agent.agent)}`, { replace: true }));
      return [];
    }
    if ([400, 404].includes(read.error?.status) && !read.data) return notFound(t("agents.unknown"));
    const row = read.data?.agent ?? {};
    const name = (read.data?.kind === "routine" ? row.agent : row.name ?? row.agent) ?? id.split(":").at(-1);
    page.title = titled(name);
    const gone = removal(page, read.data);
    const to = mailTo(id, row);
    return [
      heading([avatar(name, row.avatar_url, "agent", appOf(read.data?.kind, row, read.data?.routines)), page.title],
        h("div", { class: "actions" }, to && writer(page, { to }), row.agent && button(t("rename"), () => rename(page, row.agent), { kind: "quiet" }), gone && button(t("remove"), gone, { kind: "danger" }))),
      loaded(read, (data) => details(page, data)),
    ];
  };
};
