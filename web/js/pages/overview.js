// The switchboard at a glance: the instance, who is connected, and the projects.

import { h } from "../dom.js";
import { duration, number, t } from "../i18n.js";
import { bool, list, maybe, num, shape, str } from "../shape.js";
import { avatar, code, empty, facts, heading, lamp, link, loaded } from "../ui.js";
import { AGENTS, all } from "./agents.js";
import { card } from "./projects.js";

export const ENDPOINT = {
  id: str, label: str, kind: str, short_label: maybe(str), detail: maybe(str), avatar_url: maybe(str), state: maybe(str),
};
const PROJECT = {
  slug: str, name: str, archived: bool, turn_cap: maybe(num), memory_count: num, open_count: num,
};
export const BOARD = shape({
  runtime: shape({ mcp_url: maybe(str), online: bool, host: maybe(str), version: str, uptime_seconds: num }),
  projects: list(shape({ ...PROJECT, sources: list(shape(ENDPOINT)), agents: list(shape(ENDPOINT)) })),
  unassigned: list(shape(ENDPOINT)),
});

const line = (agent) => h("li", { key: agent.id }, h("a", { href: `/agents/${encodeURIComponent(agent.id)}` },
  avatar(agent.name, agent.picture, "agent", agent.app), h("b", {}, agent.name), h("small", {}, agent.kind), lamp(agent.state)));

const part = (title, items, list) => h("section", {}, h("h2", {}, title, h("small", {}, number(items.length))), list);

export default (page) => {
  const board = page.read("/api/board", { shape: BOARD, stale: 15_000 });
  const agents = page.read("/api/agents", { shape: AGENTS });
  return () => [
    heading(t("nav.overview")),
    loaded([board, agents], ({ runtime, projects }, data) => {
      const connected = all(data);
      return [
        h("div", { class: "runtime" },
          lamp(runtime.online ? "on" : "fault", runtime.online ? t("runtime.on") : t("runtime.off"), { words: true }),
          facts([[t("host"), runtime.host], [t("uptime"), duration(runtime.uptime_seconds)], [t("version"), runtime.version]]),
          runtime.mcp_url && code(runtime.mcp_url, t("copy.address"))),
        connected.length ? part(t("nav.agents"), connected, h("ul", { class: "loose" }, connected.map(line)))
          : empty(t("agents.none"), link(t("agents.connect"), "/agents?view=setup", "main")),
        projects.length > 0 && part(t("projects"), projects, h("ul", { class: "cards" }, projects.map(card))),
      ];
    }),
  ];
};
