// The switchboard at a glance: the instance, who is connected, what was said last, and the projects.

import { crab } from "../crab.js";
import { h } from "../dom.js";
import { number, t } from "../i18n.js";
import { lines } from "../lines.js";
import { bool, list, maybe, num, shape, str } from "../shape.js";
import { copier, heading, lamp, loaded } from "../ui.js";
import { AGENTS, all } from "./agents.js";
import { INBOX, asking, conversationRow } from "./inbox.js";
import { card } from "./projects.js";
import { writer } from "../write.js";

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

const count = (items) => items.length > 0 && h("small", {}, number(items.length));

export default (page) => {
  const board = page.read("/api/board", { shape: BOARD, stale: 15_000 });
  const agents = page.read("/api/agents", { shape: AGENTS });
  const inbox = page.read("/api/inbox?limit=6", { shape: INBOX, every: 30_000 });
  return () => {
    const { runtime } = board.data ?? {};
    const online = runtime && lamp(runtime.online ? "on" : "fault", runtime.online ? t("runtime.on") : t("runtime.off"), { words: true });
    return [
      heading(t("nav.overview"), online, [
        runtime?.mcp_url && h("p", { class: "line" }, h("span", { title: runtime.mcp_url }, runtime.mcp_url), copier(runtime.mcp_url, t("copy.address"))),
        crab(148, 122, "keeper")]),
      loaded([board, agents, inbox], ({ projects }, data, mail) => {
        const connected = all(data);
        return [
          h("section", { class: "room", "data-place": "agents", key: "agents" }, h("h2", {}, t("nav.agents"), count(connected)), lines(connected)),
          connected.length > 0 && h("section", { class: "latest", "data-place": "inbox", key: "latest" },
            h("header", {}, h("h2", {}, h("a", { href: "/inbox" }, t("nav.inbox"))), writer(page)),
            asking(mail), mail.conversations.length > 0 && h("ul", { class: "mail" }, mail.conversations.map((c) => conversationRow(c)))),
          projects.length > 0 && h("section", { key: "projects" }, h("h2", {}, t("projects"), count(projects)), h("ul", { class: "cards" }, projects.map(card))),
        ];
      }),
    ];
  };
};
