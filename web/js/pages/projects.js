// Every project, a place for memory, and how to start one.

import { post } from "../api.js";
import { h } from "../dom.js";
import { t } from "../i18n.js";
import { nameOfEnd } from "../links.js";
import { list, maybe, shape, str } from "../shape.js";
import { avatar, button, colour, empty, field, formDialog, heading, input, loaded, save } from "../ui.js";
import { BOARD } from "./overview.js";

export const PROJECTS = shape({ projects: list(shape({ slug: str, name: maybe(str) })) });

export const card = (p) => h("li", { key: p.slug },
  h("article", { class: `card ${colour(p.slug)}` },
    h("h3", {}, h("a", { href: `/projects/${encodeURIComponent(p.slug)}` }, p.name || p.slug)),
    h("div", { class: "stand" },
      h("ul", {}, p.agents.map((a) => h("li", { key: a.id, title: nameOfEnd(a) }, avatar(nameOfEnd(a), a.avatar_url, "agent", a.kind),
        h("span", { class: "sr" }, nameOfEnd(a))))),
      h("p", {}, p.memory_count > 0 && t("project.notes", { count: p.memory_count })))));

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
    loaded(board, ({ projects }) => (projects.length ? h("ul", { class: "cards" }, projects.map(card)) : empty(t("projects.none"), add("main")))),
  ];
};
