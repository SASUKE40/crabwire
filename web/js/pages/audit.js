// The log of everything that went through the switchboard.

import { query } from "../api.js";
import { h } from "../dom.js";
import { t } from "../i18n.js";
import { forget, paged } from "../paged.js";
import { remark, sentence } from "../sentences.js";
import { any, list, maybe, num, shape, str } from "../shape.js";
import { choice, empty, heading, lamp, loaded, platformName, project, table, time } from "../ui.js";

const AUDIT = shape({
  items: list(shape({
    id: num, at: str, origin: maybe(str), source: maybe(str), destination: maybe(str), action: str, outcome: maybe(str),
    target: maybe(str), detail: maybe(str), project: maybe(str), metadata: maybe(any),
  })),
  next_cursor: maybe(num),
});

const TABS = {
  all: null,
  routes: "route_set,route_remove,auto_link,auto_route,visibility_set",
  tokens: "token_claim,routine_claim,connect_code,connect_redeem,connect_revoke,register,routine_register,routine_add,routine_remove,add,remove",
  memory: "memory_write,memory_delete,memory_move,memory_promote,cross_read",
  messages: "agent_send,send,delegate,fire,reply,post,react,request_write,listen_note,turn_cap,conversation_resume,cancel,webhook,chat_event,send_refused,send_key_fallback,owner_delivery",
};
const STATE = { "": "on", ok: "on", refused: "fault", error: "fault", failed: "fault" };

const CELLS = {
  when: (row) => time(row.at),
  project: (row) => project(row.project),
  who: (row) => row.source && h("b", {}, row.source === "owner" ? t("owner") : row.source),
  what: (row) => h("span", { class: "said" }, lamp(STATE[row.outcome ?? ""] ?? "off", row.outcome || "ok"), h("span", {}, sentence(row))),
  detail: (row) => remark(row) && h("small", {}, remark(row)),
  via: (row) => row.origin && h("small", {}, row.origin[0].toUpperCase() + platformName(row.origin).slice(1)),
};
const NAMES = Object.keys(CELLS);
const ALWAYS = ["when", "what"];

const line = (row, names) => ({ key: row.id, cells: names.map((name) => ({ class: `col-${name}`, inside: CELLS[name](row) })) });

export default (page) => {
  let tab = "all";
  forget("/api/audit");
  return () => {
    const address = query("/api/audit", { limit: 25, actions: TABS[tab] });
    const read = page.read(address, { shape: AUDIT });
    return [
      heading(t("nav.audit")),
      choice(t("filter.show"), Object.keys(TABS).map((name) => [name, t(`audit.tab.${name}`)]), tab, (value) => { tab = value; page.redraw(); }),
      loaded(read, (data) => {
        const [rows, more] = paged(page, address, data, { rows: "items", next: "next_cursor", param: "cursor", check: AUDIT });
        // What no row has gets no column.
        const names = NAMES.filter((name) => ALWAYS.includes(name) || rows.some((row) => CELLS[name](row)));
        return rows.length
          ? [h("div", { class: "log" }, table(names.map((name) => t(`audit.${name}`)), rows.map((row) => line(row, names)))), more]
          : empty(t("audit.none"));
      }),
    ];
  };
};
