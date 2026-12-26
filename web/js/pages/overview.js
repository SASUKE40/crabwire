// The switchboard at a glance: the instance, its projects, and what has no project yet.

import { h } from "../dom.js";
import { duration, number, said, t } from "../i18n.js";
import { bool, list, maybe, num, shape, str } from "../shape.js";
import { PLATFORMS, avatar, code, colour, empty, facts, heading, lamp, link, loaded, platformName } from "../ui.js";
import { agentHref, sourceHref } from "../links.js";

export const ENDPOINT = {
  id: str, label: str, kind: str, short_label: maybe(str), detail: maybe(str), avatar_url: maybe(str), state: maybe(str),
};
const PROJECT = {
  slug: str, name: str, archived: bool, turn_cap: maybe(num), memory_count: num, open_count: num,
};
const BOARD = shape({
  runtime: shape({ mcp_url: maybe(str), online: bool, host: maybe(str), version: str, uptime_seconds: num }),
  projects: list(shape({ ...PROJECT, sources: list(shape(ENDPOINT)), agents: list(shape(ENDPOINT)) })),
  unassigned: list(shape(ENDPOINT)),
});

const projectFacts = (p) => [
  t("project.open", { count: p.open_count }), t("project.notes", { count: p.memory_count }),
  p.turn_cap ? t("project.cap", { count: p.turn_cap }) : t("project.cap.off"),
].join(" · ");

const card = (p) => h("li", { key: p.slug },
  h("article", { class: `card ${colour(p.slug)}` },
    h("h3", {}, h("a", { href: `/projects/${encodeURIComponent(p.slug)}` }, p.name || p.slug)),
    p.sources.length > 0 && h("p", { class: "sources" }, p.sources.map((s) => said(s, "label")).join(", ")),
    h("ul", { class: "lines" }, p.agents.map((a) =>
      h("li", { key: a.id }, lamp(a.state), h("span", {}, said(a, "label"))))),
    h("p", { class: "small" }, projectFacts(p))));

const loose = (item) => {
  const href = agentHref(item.id) ?? sourceHref(item);
  const inside = [avatar(said(item, "label"), item.avatar_url, agentHref(item.id) ? "agent" : "place"), h("b", {}, said(item, "label")),
    h("small", {}, [PLATFORMS.includes(item.kind) && platformName(item.kind), said(item, "detail") ?? item.kind].filter(Boolean).join(" · ")), item.state && lamp(item.state)];
  return h("li", { key: item.id }, href ? h("a", { href }, inside) : h("div", {}, inside));
};

export default (page) => {
  const board = page.read("/api/board", { shape: BOARD, stale: 15_000 });
  return () => [
    heading(t("nav.overview")),
    loaded(board, ({ runtime, projects, unassigned }) => [
      h("div", { class: "runtime" },
        lamp(runtime.online ? "on" : "fault", runtime.online ? t("runtime.on") : t("runtime.off"), { words: true }),
        facts([[t("host"), runtime.host], [t("uptime"), duration(runtime.uptime_seconds)], [t("version"), runtime.version]]),
        runtime.mcp_url && code(runtime.mcp_url, t("copy.address"))),
      h("section", { id: "projects" }, h("h2", {}, t("projects"), projects.length > 0 && h("small", {}, number(projects.length))),
        projects.length ? h("ul", { class: "cards" }, projects.map(card)) : empty(t("projects.none"), link(t("agents.connect"), "/agents?view=setup", "main"))),
      unassigned.length > 0 && h("section", {}, h("h2", {}, t("unassigned")), h("ul", { class: "loose" }, unassigned.map(loose))),
    ]),
  ];
};
