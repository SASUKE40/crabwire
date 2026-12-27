// The table of channel modes, and who answers in each chat.

import { post, put } from "./api.js";
import { h } from "./dom.js";
import { said, t } from "./i18n.js";
import { titled } from "./names.js";
import { any, bool, dict, list, maybe, num, shape, str } from "./shape.js";
import { button, empty, errorText, loaded, outside, project, save, select, table, time, toast, toggle } from "./ui.js";

const ROW = shape({
  block: str, space: str, channel: maybe(str), name: maybe(str), kind: str, mode: str, source: str, project: maybe(str),
  target: maybe(str), override_channel: maybe(str), actions: maybe(list(str)), triage_actions: maybe(list(str)),
  digest: maybe(shape({ pending: num })), problems: maybe(list(any)),
});
const MODES = shape({
  schema: shape({ modes: list(str), dm_modes: list(str), actions: list(str) }),
  spaces: list(ROW), dm: list(shape({ block: str, mode: str })),
  github: maybe(shape({ installations: maybe(list(shape({ block: maybe(str), permissions: maybe(any), permissions_url: maybe(str) }))) })),
});
export const TARGETS = shape({
  targets: list(shape({ address: str, block: str, kind: str, id: str, name: str, avatar_url: maybe(str), slugs: maybe(list(str)) })),
});

const WRITES = ["label", "comment", "open_issue", "link_duplicate"];

const idOf = (row) => [row.block, row.space, row.channel ?? ""].join("\n");

const plain = (name) => name?.replace(/^#/, "").toLowerCase();

/** Whether the override of a row is for this very place, not for its parent channel or the whole space. */
function ownsOverride(row, rows) {
  const at = row.override_channel ?? null;
  if (at === null) return false;
  if (at !== "") return at === row.channel || plain(at) === plain(row.name);
  // A space with a single place, such as a repository, is that place.
  return !row.channel || rows.filter((r) => r.block === row.block && r.space === row.space).length === 1;
}

const targetOptions = (targets) => targets.filter((x) => x.kind !== "project").map((x) => [x.address, titled(x.name)]);

/** Options with the bound agent first when it is no longer in the list. */
function withBound(options, bound) {
  return !bound || options.some(([id]) => id === bound) ? options : [[bound, bound], ...options];
}

/** Edits wait in `drafts` until they are saved together. Returns a view of the rows that `wanted` picks. */
export function modeTable(page, wanted) {
  const drafts = new Map();
  const failures = new Map();
  const marked = new Set();
  let owners = new Set();

  const edit = (row, change) => {
    const id = idOf(row);
    const draft = { ...drafts.get(id), ...change };
    if (draft.mode === row.mode && owners.has(id)) delete draft.mode;
    if (draft.target === (row.target ?? "")) delete draft.target;
    if (draft.actions && String(draft.actions) === String(row.triage_actions ?? [])) delete draft.actions;
    // Without an override there is nothing to give up.
    if (draft.mode === "inherit" && !owners.has(id)) {
      drafts.delete(id);
    } else if (Object.keys(draft).length) drafts.set(id, draft);
    else drafts.delete(id);
    failures.delete(id);
    page.redraw();
  };

  const saveAll = async (rows) => {
    const waiting = rows.filter((row) => drafts.has(idOf(row)));
    await Promise.all(waiting.map(async (row) => {
      const id = idOf(row);
      const draft = drafts.get(id);
      const channel = (owners.has(id) ? row.override_channel : row.channel) ?? "";
      try {
        await post("/api/modes", { block: row.block, space: row.space, channel, mode: row.mode, ...draft });
        drafts.delete(id);
        failures.delete(id);
      } catch (error) {
        failures.set(id, errorText(error));
      }
    }));
    await save(null, null, "/api/modes", "/api/board");
    if (failures.size) toast(t("modes.failed", { count: failures.size }), { bad: true });
    else toast(t("saved"));
  };

  const actions = (row, draft, schema, github) => {
    const chosen = draft.actions ?? row.triage_actions ?? [];
    const app = row.kind === "repo" && github?.installations?.find((i) => i.block === row.block);
    const locked = app && app.permissions?.issues !== "write";
    return h("div", { class: "switches" }, schema.actions.map((action) => {
      const off = Boolean(locked && WRITES.includes(action));
      const flip = (on) => edit(row, { actions: on ? [...chosen, action] : chosen.filter((a) => a !== action) });
      return toggle(t(`action.${action}`), chosen.includes(action) && !off, flip, { disabled: off });
    }), locked && outside(t("modes.permission"), app.permissions_url));
  };

  const line = (row, data, options) => {
    const id = idOf(row);
    const draft = drafts.get(id) ?? {};
    const mode = draft.mode ?? row.mode;
    const modes = row.kind === "dm" ? data.schema.dm_modes : data.schema.modes;
    const choices = [...modes.map((m) => [m, t(`mode.${m}`)]), ["inherit", t("mode.inherit")]];
    const target = draft.target ?? row.target ?? "";
    const label = row.name || row.channel || row.space;
    const notes = [failures.get(id), ...(row.problems ?? []).map((p) => (typeof p === "string" ? p : said(p, "text")))].filter(Boolean);
    const mark = (on) => { marked[on ? "add" : "delete"](id); page.redraw(); };
    return {
      key: id, class: drafts.has(id) ? "edited" : "",
      cells: [
        h("label", { class: "pick" },
          h("input", { type: "checkbox", checked: marked.has(id), onchange: (e) => mark(e.currentTarget.checked) }),
          h("span", {}, h("b", {}, label), h("small", {}, row.space === label ? row.block : `${row.block} · ${row.space}`))),
        project(row.project),
        [select(choices, mode, (value) => edit(row, { mode: value }), { "aria-label": `${t("modes.mode")}: ${label}` }),
          h("small", {}, t(`source.${row.source}`))],
        mode !== "off" && mode !== "inherit" && row.kind !== "repo" && select([["", t("inherit")], ...withBound(options, target)], target,
          (value) => edit(row, { target: value }), { "aria-label": `${t("modes.target")}: ${label}` }),
        [mode === "triage" && actions(row, draft, data.schema, data.github),
          row.digest?.pending > 0 && h("small", {}, t("modes.digest", { count: row.digest.pending }), row.digest.next_at && [" · ", time(row.digest.next_at)]),
          notes.map((note) => h("p", { class: "bad" }, note))],
      ],
    };
  };

  const bulk = (rows, data, options) => {
    const chosen = rows.filter((row) => marked.has(idOf(row)));
    const all = (change) => { for (const row of chosen) edit(row, change); };
    const fits = (mode) => chosen.every((row) => row.kind !== "dm" || data.schema.dm_modes.includes(mode));
    const modes = data.schema.modes.filter(fits).map((m) => [m, t(`mode.${m}`)]);
    return chosen.length > 0 && [
      h("b", {}, t("chosen", { count: chosen.length })),
      select([["", t("modes.mode")], ...modes, ["inherit", t("mode.inherit")]], "", (v) => v && all({ mode: v }), { "aria-label": t("modes.mode") }),
      select([["-", t("modes.target")], ["", t("inherit")], ...options], "-", (v) => v !== "-" && all({ target: v }), { "aria-label": t("modes.target") }),
      button(t("clear"), () => { marked.clear(); page.redraw(); }, { kind: "quiet" }),
    ];
  };

  return () => loaded([
    page.read("/api/modes", { shape: MODES, stale: 15_000 }), page.read("/api/targets", { shape: TARGETS, stale: 60_000 }),
  ], (data, { targets }) => {
    const rows = data.spaces.filter(wanted);
    owners = new Set(rows.filter((row) => ownsOverride(row, data.spaces)).map(idOf));
    if (!rows.length) return empty(t("modes.none"));
    const options = targetOptions(targets);
    const changes = rows.filter((row) => drafts.has(idOf(row))).length;
    const picked = bulk(rows, data, options);
    return [
      table([t("modes.channel"), t("project"), t("modes.mode"), t("modes.target"), t("modes.notes")], rows.map((row) => line(row, data, options))),
      (changes > 0 || picked) && h("div", { class: "savebar", key: "savebar" }, picked, changes > 0 && [
        h("span", { class: "grow" }, t("changes", { count: changes })),
        button(t("discard"), () => { drafts.clear(); failures.clear(); page.redraw(); }, { kind: "quiet" }),
        button(t("save"), () => saveAll(rows), { kind: "main" }),
      ]),
    ];
  });
}

const MAIN = maybe(shape({ target: str, name: str, level: maybe(str) }));
const CHAT_BLOCK = shape({
  block: str, title: str, caps: dict(),
  spaces: list(shape({ space: str, main: MAIN, chats: list(shape({ chat: str, name: maybe(str), dm: maybe(bool), main: MAIN })) })),
});
const CHATS = shape({ blocks: list(CHAT_BLOCK), targets: maybe(list(shape({ slug: str, name: str, kind: str }))) });

/** "Who answers here": each choice is saved at once. */
export function answerers(page, wanted) {
  return () => loaded(page.read("/api/chat-routing", { shape: CHATS, stale: 15_000 }), ({ blocks, targets }) => {
    const options = (targets ?? []).filter((x) => x.kind !== "project").map((x) => [x.slug, titled(x.name)]);
    const rows = blocks.filter((b) => wanted(b.block)).flatMap((b) => b.spaces.flatMap((s) => {
      const row = (chat, label, note, main) => {
        const own = main && (main.level === (chat ? "chat" : "space")) ? main.target : "";
        const inherited = main && !own ? `${t("inherit")}: ${titled(main.name)}` : t("nobody");
        const change = async (target) => {
          await save(put("/api/chat-routing", { block: b.block, space: s.space, chat, target }), t("saved"), "/api/chat-routing", "/api/modes");
        };
        return {
          key: `${b.block}\n${s.space}\n${chat}`,
          cells: [[h("b", {}, label), h("small", {}, note)],
            select([["", inherited], ...withBound(options, own)], own, (value) => change(value).catch((error) => {
              toast(errorText(error), { bad: true });
              page.redraw();
            }), { "aria-label": `${t("answers")}: ${label}` })],
        };
      };
      const chats = b.caps.direct_only ? [] : s.chats;
      return [row("", s.space, b.title, s.main), ...chats.map((c) => row(c.chat, c.name || c.chat, c.dm ? t("direct") : s.space, c.main))];
    }));
    return rows.length > 0 && table([t("modes.channel"), t("answers")], rows);
  });
}
