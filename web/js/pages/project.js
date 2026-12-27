// One project: what is remembered in it, and who uses it.

import { del, path } from "../api.js";
import { h } from "../dom.js";
import { t } from "../i18n.js";
import { agentHref, detailOfEnd, nameOfEnd } from "../links.js";
import { titled } from "../names.js";
import { forget } from "../paged.js";
import { any, bool, list, maybe, shape, str } from "../shape.js";
import { avatar, button, colour, confirmRemoval, empty, facts, heading, lamp, loaded, notFound, save, section, time } from "../ui.js";
import { ENDPOINT } from "./overview.js";

const PROJECT = shape({
  project: shape({ slug: str, name: str, archived: bool, created_at: maybe(str) }),
  agents: list(shape(ENDPOINT)),
  memory: list(shape({ id: any, key: maybe(str), title: maybe(str), updated_at: maybe(str), by: any })),
});

const name = (by) => titled(by && typeof by === "object" ? by.label ?? by.name : by);

const member = (agent) => h("li", { key: agent.id }, h(agentHref(agent.id) ? "a" : "div", { href: agentHref(agent.id) },
  avatar(nameOfEnd(agent), agent.avatar_url, "agent", agent.kind), h("b", {}, nameOfEnd(agent)), detailOfEnd(agent) && h("small", {}, detailOfEnd(agent)), agent.state && lamp(agent.state)));

function details(slug, d) {
  const all = `/memory?scope=${encodeURIComponent(`project:${slug}`)}`;
  if (!d.memory.length && !d.agents.length) return empty(t("project.unused"));
  return [
    d.memory.length > 0 && section(t("nav.memory"), h("ul", { class: "rows" }, d.memory.map((m) =>
      h("li", { key: m.id }, h("a", { href: `${all}&id=${encodeURIComponent(m.id)}` }, h("b", {}, m.title || m.key),
        h("small", {}, name(m.by)), time(m.updated_at))))),
    h("a", { class: "btn quiet", href: all }, t("all"))),
    d.agents.length > 0 && section(t("nav.agents"), h("ul", { class: "loose" }, d.agents.map(member))),
    facts([[t("project.fact.created"), time(d.project.created_at)], [t("project.fact.archived"), d.project.archived && t("yes")]]),
  ];
}

async function remove(page, slug) {
  if (!(await confirmRemoval(t("note.delete.ask", { name: page.title }), t("delete"), t("project.delete.text")))) return;
  await del(path`/api/projects/${slug}`);
  forget("/api/memory");
  page.go("/projects", { replace: true });
  await save(null, t("removed"), "/api/projects", "/api/memory", "/api/board");
}

export default (page) => {
  const [slug] = page.args;
  page.host.classList.add(colour(slug));
  return () => {
    const read = page.read(path`/api/board/projects/${slug}`, { shape: PROJECT, stale: 15_000, retry: false });
    if (read.error?.status === 404) return notFound(t("project.unknown"));
    page.title = read.data?.project.name || slug;
    return [
      heading(page.title, read.data && h("div", { class: "actions" }, button(t("delete"), () => remove(page, slug), { kind: "danger" }))),
      loaded(read, (d) => details(slug, d)),
    ];
  };
};
