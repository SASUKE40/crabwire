// The shared notes: by scope, one note with its history, and the backup.

import { changed, del, path, post, query } from "../api.js";
import { backup } from "../backup.js";
import { cloud } from "../cloud.js";
import { crab } from "../crab.js";
import { h } from "../dom.js";
import { number, t } from "../i18n.js";
import { titled } from "../names.js";
import { icon } from "../icons.js";
import { markdown } from "../markdown.js";
import { any, dict, list, maybe, num, shape, str } from "../shape.js";
import {
  button, confirm, confirmRemoval, empty, facts, field, form, formDialog, heading, input, loaded, notFound, save, select, tabs, time,
} from "../ui.js";
import { forget, paged } from "../paged.js";
import { PROJECTS } from "./projects.js";

const NOTE = { id: any, scope: str, namespace: maybe(str), key: maybe(str), title: maybe(str), summary: maybe(str), writer: maybe(any), updated_at: any, path: maybe(str) };
const LIST = shape({ scopes: dict(dict(num)), items: list(shape(NOTE)), next_offset: maybe(num) });
const ONE = shape({ entry: shape({
  ...NOTE, body: str, tags: maybe(list(str)), history: maybe(list(shape({ rev: num, at: any, source: maybe(str), action: maybe(str) }))),
}) });
const PAGE = 50;

/** Where a path of this scope has to start. */
function rootOf(scope) {
  const [kind, name] = scope.split(":");
  return name ? `/memories/${kind}s/${name}/` : "/memories/general/";
}

const count = (namespaces) => Object.values(namespaces ?? {}).reduce((sum, n) => sum + n, 0);
const writerOf = (note) => titled(typeof note.writer === "object" ? note.writer?.name ?? note.writer?.label : note.writer);

function scopePicker(scopes, scope, choose) {
  // An agent without notes has nothing to show.
  const names = Object.keys(scopes).filter((name) => !name.startsWith("agent:") || count(scopes[name]));
  if (!names.includes(scope)) names.push(scope);
  const label = (name) => (name.startsWith("agent:") ? titled(name.slice(6)) : name.split(":")[1]);
  const option = (name) => [name, `${name === "general" ? t("scope.general") : label(name)} (${number(count(scopes[name]))})`];
  const group = (label, prefix) => {
    const found = names.filter((name) => name.startsWith(prefix)).sort();
    return found.length > 0 && { group: label, options: found.map(option) };
  };
  return select([option("general"), group(t("projects"), "project:"), group(t("nav.agents"), "agent:")].filter(Boolean), scope, choose,
    { "aria-label": t("scope") });
}

// ---- One note ----

const after = async (page, answer, scope) => {
  forget("/api/memory");
  await changed("/api/memory", "/api/board");
  page.go(query("/memory", { scope: scope ?? page.params.get("scope"), id: answer?.id ?? page.params.get("id") }), { replace: true });
};

function editor(page, note, done) {
  return form([
    field(t("note.title"), input("title", { value: note.title ?? "", maxlength: 200, required: true })),
    field(t("note.body"), h("textarea", { name: "body", class: "tall", maxlength: 20000, value: note.body })),
    field(t("note.tags"), input("tags", { value: (note.tags ?? []).join(", ") })),
  ], t("save"), async (v) => {
    const tags = v.tags.split(",").map((tag) => tag.trim()).filter(Boolean);
    await save(post(path`/api/memory/${note.id}/edit`, { title: v.title, body: v.body, tags }), t("saved"), "/api/memory");
    done();
  }, button(t("cancel"), done, { kind: "quiet" }));
}

const rename = (page, note) => {
  const root = rootOf(note.scope);
  return formDialog(t("rename"), field(t("note.path"), input("path", {
    value: note.path, required: true, maxlength: 250, pattern: `${root.replace(/[/\-.]/g, "\\$&")}.+`, "data-rule": t("field.path", { root }), autofocus: true,
  })), t("rename"), async (v) => after(page, await save(post(path`/api/memory/${note.id}/rename`, { path: v.path }), t("saved"))));
};

async function move(page, note) {
  const read = page.read("/api/projects", { shape: PROJECTS, stale: 60_000 });
  if (!read.data) await read.reload();
  if (!read.data) throw read.error;
  const free = read.data.projects.filter((p) => !p.archived && `project:${p.slug}` !== note.scope);
  await formDialog(t("note.move"), field(t("project"), h("select", { name: "to", required: true },
    free.map((p) => h("option", { value: `project:${p.slug}` }, p.name || p.slug)))), t("note.move"), async (v) =>
    after(page, await save(post(path`/api/memory/${note.id}/move`, { to_scope: v.to }), t("saved")), v.to));
}

async function promote(page, note) {
  if (!(await confirm(t("note.promote.ask"), t("note.promote")))) return;
  await after(page, await save(post(path`/api/memory/${note.id}/promote`), t("saved")), "general");
}

async function remove(page, note) {
  if (!(await confirmRemoval(t("note.delete.ask", { name: note.title || note.key || note.path }), t("delete")))) return;
  await del(path`/api/memory/${note.id}`);
  forget("/api/memory");
  page.go(query("/memory", { scope: note.scope }), { replace: true });
  await save(null, t("removed"), "/api/memory", "/api/board");
}

async function restore(note, rev) {
  if (await confirm(t("note.restore.ask", { rev }), t("note.restore"))) {
    await save(post(path`/api/memory/${note.id}/restore`, { rev }), t("saved"), "/api/memory");
  }
}

function theNote(page, state, id) {
  const back = h("a", { class: "btn quiet back", href: query("/memory", { scope: page.params.get("scope") }) }, icon("back"), t("nav.memory"));
  const read = page.read(query("/api/memory", { id }), { shape: ONE });
  if (read.error?.status === 404) return [back, notFound(t("note.unknown"))];
  if (!read.data) return [back, loaded(read, () => null)];
  return loaded(read, ({ entry: note }) => {
    if (state.editing === id) return [back, editor(page, note, () => { state.editing = null; page.redraw(); })];
    return [
      h("header", { class: "thread" }, back, h("h2", {}, note.title || note.key || note.path), h("p", { class: "small" }, h("code", {}, note.path))),
      h("div", { class: "actions" },
        button(t("edit"), () => { state.editing = id; page.redraw(); }, { kind: "main" }),
        button(t("rename"), () => rename(page, note)), button(t("note.move"), () => move(page, note)),
        note.scope !== "general" && button(t("note.promote"), () => promote(page, note)),
        button(t("delete"), () => remove(page, note), { kind: "danger" })),
      h("div", { class: "text note", dir: "auto" }, markdown(note.body)),
      note.tags?.length > 0 && h("div", { class: "chips" }, note.tags.map((tag) => h("span", { class: "chip" }, tag))),
      facts([[t("note.writer"), writerOf(note)], [t("note.author"), titled(note.created_by)], [t("note.source"), note.sync_source], [t("note.updated"), time(note.updated_at)]]),
      note.history?.length > 0 && h("details", {}, h("summary", {}, t("history")), h("ul", { class: "rows" }, note.history.map((r, i) =>
        h("li", { key: r.rev }, h("div", {}, h("b", {}, `#${r.rev}`), h("span", {}, r.action), h("small", {}, r.source), time(r.at),
          i > 0 && button(t("note.restore"), () => restore(note, r.rev), { kind: "small" })))))),
    ];
  });
}

// ---- The list ----

let typed;

function theList(page, scope, id) {
  const q = page.params.get("q") ?? "";
  const go = (values) => page.go(query("/memory", { scope, id, q, ...values }), { replace: true });
  const address = query("/api/memory", { scope, limit: PAGE, q });
  const listed = page.read(address, { shape: LIST });
  const search = (event) => {
    const { value } = event.currentTarget;
    clearTimeout(typed);
    typed = setTimeout(() => go({ q: value.trim() && value }), 300);
  };
  const scopes = page.read("/api/memory?limit=1", { shape: LIST });
  return [
    h("div", { class: "filters" }, scopePicker(scopes.data?.scopes ?? {}, scope, (value) => go({ scope: value, id: null, q: null })),
      h("div", { class: "searchbar" }, icon("search"),
        input("q", { type: "search", "aria-label": t("search"), placeholder: t("search"), maxlength: 500, value: q, oninput: search }))),
    loaded(listed, (data) => {
      const [items, more] = paged(page, address, data, { rows: "items", next: "next_offset", param: "offset", check: LIST });
      return [items.length ? h("ul", { class: "mail notes" }, items.map((note) => h("li", { key: note.id },
        h("a", { href: query("/memory", { scope, id: note.id, q }), "aria-current": String(note.id) === id ? "page" : null },
          h("b", { class: "title" }, note.title || note.key || note.path), time(note.updated_at),
          h("span", { class: "small" }, [writerOf(note), note.snippet ?? note.summary].filter(Boolean).join(" · "))))))
        : empty(q ? t("nothing") : t("memory.none")), more];
    }),
  ];
}

export default (page) => {
  const state = { editing: null };
  const [saveCopies, saveAway] = [backup(page), cloud(page)];
  return () => {
    const { params } = page;
    const scope = params.get("scope") ?? "general";
    const id = params.get("id");
    const saving = params.get("view") === "backup";
    const top = heading(t("nav.memory"), null,
      tabs(t("nav.memory"), [["/memory", t("notes"), !saving], ["/memory?view=backup", t("backup"), saving]]));
    if (saving) return [top, saveAway(), saveCopies()];
    return h("div", { class: `split ${id ? "open" : ""}` },
      h("section", { class: "side", "aria-label": t("notes") }, top, theList(page, scope, id)),
      h("section", { class: "content", key: id ?? "none", "aria-label": t("note") }, id ? theNote(page, state, id)
        : h("div", { class: "resting" }, crab(128, 128))));
  };
};
