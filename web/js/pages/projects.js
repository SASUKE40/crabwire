// Every project, how to start one, and what belongs to none.

import { post } from "../api.js";
import { h } from "../dom.js";
import { t } from "../i18n.js";
import { agentHref, detailOfEnd, nameOfEnd, sourceHref } from "../links.js";
import { PLATFORMS, avatar, button, colour, empty, field, formDialog, heading, input, lamp, loaded, platformName, save } from "../ui.js";
import { BOARD } from "./overview.js";

const projectFacts = (p) => [
  p.open_count > 0 && t("project.open", { count: p.open_count }), p.memory_count > 0 && t("project.notes", { count: p.memory_count }),
].filter(Boolean).join(" · ");

export const card = (p) => h("li", { key: p.slug },
  h("article", { class: `card ${colour(p.slug)}` },
    h("h3", {}, h("a", { href: `/projects/${encodeURIComponent(p.slug)}` }, p.name || p.slug)),
    p.sources.length > 0 && h("p", { class: "sources" }, p.sources.map((s) => nameOfEnd(s)).join(", ")),
    h("div", { class: "stand" },
      h("ul", {}, p.agents.map((a) => h("li", { key: a.id, title: nameOfEnd(a) }, avatar(nameOfEnd(a), a.avatar_url, "agent", a.kind),
        h("span", { class: "sr" }, nameOfEnd(a))))),
      h("p", {}, projectFacts(p)))));

const loose = (item) => {
  const href = agentHref(item.id) ?? sourceHref(item);
  const inside = [avatar(nameOfEnd(item), item.avatar_url, agentHref(item.id) ? "agent" : "place", item.kind), h("b", {}, nameOfEnd(item)),
    h("small", {}, [PLATFORMS.includes(item.kind) && platformName(item.kind), detailOfEnd(item) ?? (item.detail ? null : item.kind)].filter(Boolean).join(" · ")), item.state && lamp(item.state)];
  return h("li", { key: item.id }, href ? h("a", { href }, inside) : h("div", {}, inside));
};

const create = (page) => formDialog(t("projects.new"), field(t("name"), input("name", { required: true, maxlength: 80, autofocus: true })), t("add"),
  async ({ name }) => {
    const { slug } = await save(post("/api/projects", { name }), null, "/api/board", "/api/projects");
    page.go(`/projects/${encodeURIComponent(slug)}`);
  });

export default (page) => {
  const board = page.read("/api/board", { shape: BOARD, stale: 15_000 });
  const add = (kind) => button(t("projects.new"), () => create(page), { kind });
  return () => [
    heading(t("nav.projects"), board.data?.projects.length > 0 && add("")),
    loaded(board, ({ projects, unassigned }) => [
      projects.length ? h("ul", { class: "cards" }, projects.map(card)) : empty(t("projects.none"), add("main")),
      unassigned.length > 0 && h("section", {}, h("h2", {}, t("unassigned")), h("ul", { class: "loose" }, unassigned.map(loose))),
    ]),
  ];
};
