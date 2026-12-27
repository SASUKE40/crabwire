// The log of everything that went through the switchboard.

import { query } from "../api.js";
import { h } from "../dom.js";
import { saying, t } from "../i18n.js";
import { titled } from "../names.js";
import { icon } from "../icons.js";
import { forget, paged } from "../paged.js";
import { remark, sentence } from "../sentences.js";
import { any, list, maybe, num, shape, str } from "../shape.js";
import { choice, empty, heading, input, lamp, loaded, none, platformName, project, table, time } from "../ui.js";

const AUDIT = shape({
  items: list(shape({
    id: num, at: str, origin: maybe(str), source: maybe(str), destination: maybe(str), action: str, outcome: maybe(str),
    target: maybe(str), detail: maybe(str), project: maybe(str), metadata: maybe(any),
  })),
  next_cursor: maybe(num),
});

const TABS = {
  all: null,
  messages: "agent_send,send,delegate,fire,reply,post,react,request_write,listen_note,turn_cap,conversation_resume,cancel,webhook,chat_event,send_refused,send_key_fallback,owner_delivery",
  projects: "project_create,project_update,project_delete,auto_link",
  memory: "memory_write,memory_edit,memory_delete,memory_rename,memory_move,memory_restore,memory_promote,memory_sync,memory_import,memory_export,memory_level,memory_settings,memory_backup_configure,memory_backup_now,memory_backup_restore,memory_backup_failed,memory_cloud_connect,memory_cloud_disconnect,memory_cloud_failed,cross_read",
};
const NAMED = { projects: "nav.projects", memory: "nav.memory" };
const STATE = { "": "on", ok: "on", refused: "fault", error: "fault", failed: "fault" };

const CELLS = {
  when: (row) => time(row.at),
  project: (row) => project(row.project) || none(),
  who: (row) => row.source && h("b", {}, row.source === "owner" ? t("owner") : titled(row.source)),
  what: (row) => h("span", { class: "said" }, lamp(STATE[row.outcome ?? ""] ?? "off", row.outcome || "ok"), h("span", {}, sentence(row), remark(row) && h("small", {}, remark(row)))),
  via: (row) => row.origin && h("small", {}, row.origin[0].toUpperCase() + platformName(row.origin).slice(1)),
};
const NAMES = Object.keys(CELLS);
const ALWAYS = ["when", "project", "what"];

const line = (row, names) => ({ key: row.id, cells: names.map((name) => ({ class: `col-${name}`, inside: CELLS[name](row) })) });

/** The words that are looked for, and per word the actions whose sentence has it. */
function searching(text) {
  const words = text.toLowerCase().split(/\s+/).filter(Boolean).slice(0, 10);
  return words.length ? { q: words.join(" "), named: words.map((word) => saying("audit.", word).filter((name) => /^[a-z_]+$/.test(name))).join(";") } : {};
}

export default (page) => {
  let tab = "all";
  let wanted = "";
  let typed;
  page.onEnd(() => clearTimeout(typed));
  const search = ({ currentTarget }) => {
    clearTimeout(typed);
    typed = setTimeout(() => { wanted = currentTarget.value.trim(); page.redraw(); }, 300);
  };
  forget("/api/audit");
  return () => {
    const address = query("/api/audit", { limit: 25, actions: TABS[tab], ...searching(wanted) });
    const read = page.read(address, { shape: AUDIT });
    return [
      heading(t("nav.audit")),
      h("div", { class: "finder" }, choice(t("filter.show"), Object.keys(TABS).map((name) => [name, t(NAMED[name] ?? `audit.tab.${name}`)]), tab, (value) => { tab = value; page.redraw(); }),
        h("div", { class: "searchbar" }, icon("search"),
          input("q", { type: "search", "aria-label": t("search"), placeholder: t("search"), maxlength: 200, oninput: search }))),
      loaded(read, (data) => {
        const [rows, more] = paged(page, address, data, { rows: "items", next: "next_cursor", param: "cursor", check: AUDIT });
        // What no row has gets no column.
        const names = NAMES.filter((name) => !(name === "project" && ["all", "messages"].includes(tab)) && (ALWAYS.includes(name) || rows.some((row) => CELLS[name](row))));
        return rows.length
          ? [h("div", { class: "log" }, table(names.map((name) => t(`audit.${name}`)), rows.map((row) => line(row, names)))), more]
          : empty(t(wanted ? "nothing" : "audit.none"));
      }),
    ];
  };
};
