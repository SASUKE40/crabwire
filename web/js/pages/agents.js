// Every agent that has a line, and how to connect one more.

import { changed, path, post, query } from "../api.js";
import { h } from "../dom.js";
import { date, t } from "../i18n.js";
import { titled } from "../names.js";
import { icon } from "../icons.js";
import { setup } from "../setup.js";
import { bool, list, maybe, shape, str } from "../shape.js";
import { avatar, confirm, empty, heading, lamp, link, loaded, none, platformName, project, registrant, run, save, table, tabs, time, toast } from "../ui.js";

const WHO = maybe(shape({ kind: str }));
const TARGET = shape({ id: str, name: str, block: str, online: bool, projects: maybe(list(str)), project: maybe(str), registrant: WHO });
export const AGENTS = shape({
  keys: list(shape({ id: str, agent: str, client: maybe(str), project: maybe(str), last_used_at: maybe(str), registrant: WHO })),
  clients: maybe(list(shape({ agent: str, client: maybe(str), last_used_at: maybe(str) }))),
  routines: list(shape({ name: str, block: str, agent: maybe(str), project: maybe(str), status: maybe(str), last_seen_at: maybe(str), registrant: WHO })),
  captains: list(TARGET), dots: list(TARGET),
  pending_claims: list(shape({ name: str, project: maybe(str), claim_url: maybe(str), created_at: maybe(str), registrant: WHO })),
  static_keys: maybe(list(str)),
});
const TOUCHED = ["/api/board", "/api/targets"];
const CLAIM = /^\/routines\/claim\/owner\/[a-f0-9]{32}$/;

/** Whether the webhook that wakes an agent works. */
export function wakeState(status) {
  if (status?.startsWith("tested")) return "on";
  return !status || status === "untested" ? "off" : "fault";
}

/** Asks, removes, and leaves `page` when it shows what is gone. */
async function drop(name, text, address, page) {
  if (!(await confirm(t("remove.ask", { name: titled(name) }), t("remove"), text))) return;
  await save(post(address), t("removed"), ...TOUCHED);
  page?.go("/agents");
  await changed("/api/agents");
}

export const removeAgent = (name, page) => drop(name, t("agents.remove.text"), path`/api/agents/${name}/remove`, page);

/** Removes what wakes `agent`. What the configuration file sets cannot be removed here. */
export async function removeWebhook({ name, kind, block }, agent) {
  const base = /grok/.test(`${kind} ${block}`) ? path`/api/grok-routines/${name}/remove` : path`/api/routines/${name}/remove`;
  if (!(await confirm(t("webhook.remove.ask", { name: titled(agent) }), t("remove"), t("webhook.remove.text")))) return;
  await save(post(query(base, block ? { block } : {})), t("removed"), ...TOUCHED, "/api/agents");
}

export async function revokeKey(id, label) {
  if (!(await confirm(t("tokens.revoke.ask", { name: label }), t("tokens.revoke"), t("tokens.revoke.text")))) return;
  await save(post(path`/api/pairing/keys/${id}/revoke`), t("tokens.revoked"), "/api/agents", "/api/board");
}

const latest = (a, b) => (!a || (b && date(b) > date(a)) ? b : a);

/** Keys and browser sign-ins of one agent as one row. `fixed` are the names of the keys in the server's settings; `owner` is no agent.
 *  An agent that is only woken by a webhook is one as well. */
function clients(keys, signedIn, fixed, woken) {
  const found = new Map();
  for (const key of keys) {
    const row = found.get(key.agent) ?? { id: `key:${key.agent}`, name: key.agent, kind: t("kind.client"), app: key.client, projects: new Set(), who: key.registrant };
    if (key.project) row.projects.add(key.project);
    row.seen = latest(row.seen, key.last_used_at);
    row.state = row.seen ? "on" : "off";
    found.set(key.agent, row);
  }
  for (const client of signedIn) {
    const row = found.get(client.agent) ?? { id: `mailbox:${client.agent}`, name: client.agent, kind: t("kind.client"), app: client.client, projects: new Set() };
    row.seen = latest(row.seen, client.last_used_at);
    row.state = row.seen ? "on" : "off";
    found.set(client.agent, row);
  }
  for (const name of fixed) {
    if (name !== "owner" && !found.has(name)) found.set(name, { id: name, name, kind: t("kind.client"), projects: new Set(), state: "unknown" });
  }
  for (const { agent, kind, block, status, last_seen_at: seen } of woken) {
    if (agent && !found.has(agent)) found.set(agent, { id: `mailbox:${agent}`, name: agent, kind: t("kind.client"), app: platformName(kind ?? block), projects: new Set(), state: wakeState(status), seen, fixed: true });
  }
  for (const row of found.values()) if (!row.fixed && !fixed.includes(row.name)) row.remove = () => removeAgent(row.name);
  return [...found.values()];
}

const target = (kind) => (x) => ({
  id: `${kind}:${x.block}:${x.id}`, name: x.name, picture: x.avatar_url, app: kind === "dot" ? "dots" : null, kind: t(`kind.${kind}`), state: x.online ? "on" : "off",
  projects: x.projects ?? [x.project].filter(Boolean), who: x.registrant, seen: x.last_seen_at,
});

export function all(data) {
  return [
    ...data.pending_claims.map((x) => ({
      id: `pending:${x.name}`, name: x.name, kind: t("kind.pending"), state: "off", projects: [x.project].filter(Boolean),
      who: x.registrant, seen: x.created_at, claim: CLAIM.test(x.claim_url ?? "") && x.claim_url,
    })),
    ...data.captains.map(target("captain")), ...data.dots.map(target("dot")), ...clients(data.keys, data.clients ?? [], data.static_keys ?? [], data.routines),
  ];
}

const NOTICES = ["avatar-saved", "avatar-refused"];

function lines(data) {
  const rows = all(data);
  if (!rows.length) return empty(t("agents.none"), link(t("agents.connect"), "/agents?view=setup", "main"));
  // Worth a column only when somebody else registered an agent.
  const others = rows.some((row) => row.who && !["owner", "delegate"].includes(row.who.kind));
  const plain = rows.every((row) => row.kind === t("kind.client"));
  const placed = rows.some((row) => [...row.projects].length);
  const columns = [t("name"), ...(plain ? [] : [t("kind")]), ...(placed ? [t("projects")] : []), ...(others ? [t("registrant")] : []), t("seen"), ""];
  return table(columns, rows.map((row) => ({
    key: row.id, href: `/agents/${encodeURIComponent(row.id)}`,
    cells: [
      [avatar(row.name, row.picture, "agent", row.app), h("b", {}, titled(row.name)), lamp(row.state)],
      ...(plain ? [] : [[row.kind, row.claim && [" ", h("a", { class: "btn small", href: row.claim }, t("claim"))]]]),
      ...(placed ? [[...row.projects].length ? [...row.projects].map(project) : none()] : []), ...(others ? [registrant(row.who)] : []), time(row.seen),
      row.remove && h("button", { type: "button", class: "ghost bin", title: t("remove"), "aria-label": `${t("remove")}: ${titled(row.name)}`, onclick: (event) => run(event.currentTarget, row.remove) }, icon("trash")),
    ],
  })));
}

export default (page) => {
  const notice = page.params.get("notice");
  if (NOTICES.includes(notice)) {
    toast(t(`notice.${notice}`), { bad: notice === "avatar-refused" });
    history.replaceState(history.state, "", "/agents");
  }
  const agents = page.read("/api/agents", { shape: AGENTS });
  const view = setup(page, agents);
  return () => {
    const connecting = page.params.get("view") === "setup";
    return [
      heading(t("nav.agents"), null,
        tabs(t("nav.agents"), [["/agents", t("agents.connected"), !connecting], ["/agents?view=setup", t("agents.connect"), connecting]])),
      connecting ? view() : loaded(agents, lines),
    ];
  };
};
