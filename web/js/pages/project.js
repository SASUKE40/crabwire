// One project: its board, what is going on, and its channel modes.

import { get, path } from "../api.js";
import { board } from "../board.js";
import { h } from "../dom.js";
import { t } from "../i18n.js";
import { titled } from "../names.js";
import { agentHref, conversationHref, detailOfEnd, nameOfEnd } from "../links.js";
import { modeTable } from "../modes.js";
import { sentence } from "../sentences.js";
import { any, bool, list, maybe, num, shape, str } from "../shape.js";
import { avatar, colour, copier, empty, facts, heading, lamp, loaded, notFound, section, tabs, time } from "../ui.js";
import { ENDPOINT } from "./overview.js";

const PROJECT = shape({
  project: shape({ slug: str, name: str, archived: bool, created_at: maybe(str), turn_cap: maybe(num), memory_count: num, open_count: num }),
  agents: list(shape(ENDPOINT)), claude_project: maybe(str),
  routes: list(shape({ id: any, from: shape(ENDPOINT), to: shape(ENDPOINT), direction: str, at: maybe(str), state: maybe(str), delivery: maybe(str) })),
  conversations: list(shape({ handle: str, title: str, at: maybe(str), endpoint: maybe(shape(ENDPOINT)) })),
  history: list(shape({ id: num, at: str, action: str, by: any, destination: maybe(str), outcome: maybe(str) })),
  memory: list(shape({ id: any, key: maybe(str), title: maybe(str), updated_at: maybe(str), by: any })),
});

const name = (by) => titled(by && typeof by === "object" ? by.label ?? by.name : by);

const rows = (items, row) => h("ul", { class: "rows" }, items.map(row));

const member = (agent) => h("li", { key: agent.id }, h("a", { href: agentHref(agent.id) },
  avatar(nameOfEnd(agent), agent.avatar_url, "agent", agent.kind), h("b", {}, nameOfEnd(agent)), detailOfEnd(agent) && h("small", {}, detailOfEnd(agent)), agent.state && lamp(agent.state)));

function details(slug, d) {
  const scope = encodeURIComponent(`project:${slug}`);
  return [
    d.agents.length ? section(t("nav.agents"), h("ul", { class: "loose" }, d.agents.map(member)))
      : !d.routes.length && empty(t("project.unused")),
    d.routes.length > 0 && board(d.routes),
    section(t("conversations"), d.conversations.length > 0 && rows(d.conversations, (c) =>
      h("li", { key: c.handle }, h("a", { href: conversationHref(c.handle) }, h("b", {}, c.title),
        h("small", {}, c.endpoint && nameOfEnd(c.endpoint)), time(c.at))))),
    section(t("nav.memory"), d.memory.length > 0 && rows(d.memory, (m) =>
      h("li", { key: m.id }, h("a", { href: `/memory?scope=${scope}&id=${encodeURIComponent(m.id)}` }, h("b", {}, m.title || m.key),
        h("small", {}, name(m.by)), time(m.updated_at))))),
    section(t("history"), d.history.length > 0 && [rows(d.history, (e) =>
      h("li", { key: e.id }, h("div", {}, h("span", {}, sentence({ ...e, destination: e.action.startsWith("connect_") ? name(e.by) : null })), h("small", {}, name(e.by)), time(e.at)))),
    h("a", { class: "btn quiet", href: `/audit?project=${encodeURIComponent(slug)}` }, t("nav.audit"))]),
    facts([
      [t("project.fact.cap"), d.project.turn_cap ?? t("off")], [t("project.fact.created"), time(d.project.created_at)],
      [t("project.fact.claude"), d.claude_project], [t("project.fact.archived"), d.project.archived && t("yes")],
    ]),
  ];
}

export default (page) => {
  const [slug] = page.args;
  page.host.classList.add(colour(slug));
  const base = `/projects/${encodeURIComponent(slug)}`;
  const modes = modeTable(page, (row) => row.project === slug);
  return () => {
    const read = page.read(path`/api/board/projects/${slug}`, { shape: PROJECT, stale: 15_000, retry: false });
    if (read.error?.status === 404) return notFound(t("project.unknown"));
    const tab = page.params.get("tab") === "modes" ? "modes" : "board";
    page.title = read.data?.project.name || slug;
    const prompt = () => get("/api/prompts/coordinator", { as: "text" });
    return [
      heading(page.title, tab === "board" && copier(prompt, t("project.prompt"), { wide: true }),
        tabs(page.title, [[base, t("project.board"), tab === "board"], [`${base}?tab=modes`, t("modes"), tab === "modes"]])),
      tab === "modes" ? modes() : loaded(read, (d) => details(slug, d)),
    ];
  };
};
