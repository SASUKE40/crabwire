// Credentials: who holds one, who waits for one. Values never reach this page.

import { getSession, path, post } from "../api.js";
import { h } from "../dom.js";
import { t } from "../i18n.js";
import { any, list, maybe, shape, str } from "../shape.js";
import { button, confirm, empty, field, heading, input, loaded, registrant, run, save, section, table, time } from "../ui.js";

const ROW = { id: str, name: str, label: maybe(str), kind: maybe(str), used_by: list(str), registrant: maybe(any) };
const TOKENS = shape({
  waiting: list(shape({ ...ROW, asked_by: maybe(str), requested_at: maybe(any), expires_at: maybe(any) })),
  stored: list(shape({ ...ROW, added_by: maybe(str), added_at: maybe(any), revoke_id: maybe(str), routine_block: maybe(str), memory_scopes: maybe(list(str)) })),
});
export const PROJECTS = shape({ projects: list(shape({ slug: str, name: maybe(str) })) });

export async function revokeKey(id, label) {
  if (!(await confirm(t("tokens.revoke.ask", { name: label }), t("tokens.revoke")))) return false;
  await save(post(path`/api/pairing/keys/${id}/revoke`), t("tokens.revoked"), "/api/tokens", "/api/agents", "/api/board");
  return true;
}

async function removeRoutine(row) {
  if (!(await confirm(t("tokens.remove.ask", { name: row.label }), t("remove")))) return;
  const block = encodeURIComponent(row.routine_block ?? "");
  await save(post(`${path`/api/routines/${row.label}/remove`}?block=${block}`), t("removed"), "/api/tokens", "/api/agents", "/api/board");
}

async function removeScope(row, scope) {
  if (!(await confirm(t("tokens.scope.ask", { name: row.label, scope }), t("remove")))) return;
  await save(post(path`/api/pairing/keys/${row.revoke_id}/memory/remove`, { scope }), t("removed"), "/api/tokens");
}

const who = (name, row) => (name === "you" ? t("you") : name) ?? registrant(row.registrant);
const label = (row) => [h("b", {}, row.label ?? row.name), row.label && h("small", {}, row.name)];

const waiting = (rows) => table([t("name"), t("tokens.for"), t("tokens.asked"), t("tokens.expires")], rows.map((row) => ({
  key: row.id, cells: [label(row), row.used_by.join(", "), [who(row.asked_by, row), " ", time(row.requested_at)], time(row.expires_at)],
})));

const stored = (rows) => table([t("name"), t("tokens.for"), t("tokens.added"), t("tokens.scopes"), ""], rows.map((row) => ({
  key: `${row.id}\n${row.routine_block ?? ""}`, cells: [
    label(row), row.used_by.join(", "), [who(row.added_by, row), " ", time(row.added_at)],
    row.revoke_id && (row.memory_scopes ?? []).map((scope) =>
      h("span", { class: "chip", key: scope }, scope, h("button", {
        type: "button", "aria-label": `${t("remove")}: ${scope}`, onclick: (event) => run(event.currentTarget, () => removeScope(row, scope)),
      }, "×"))),
    row.revoke_id ? button(t("tokens.revoke"), () => revokeKey(row.revoke_id, row.label ?? row.name), { kind: "danger small" })
      : row.routine_block && button(t("remove"), () => removeRoutine(row), { kind: "danger small" }),
  ],
})));

/** A plain form: the server answers with a page that shows the code. */
function pairing(page, csrf) {
  const projects = page.read("/api/projects", { shape: PROJECTS, stale: 60_000 }).data?.projects ?? [];
  return h("form", { class: "form row", method: "post", action: "/pairing/code" },
    h("input", { type: "hidden", name: "csrf", value: csrf ?? "" }),
    field(t("agent"), input("agent", { id: "pair-agent", required: true, pattern: "[a-z0-9][a-z0-9\\-]{0,39}", "data-rule": t("field.agent"), placeholder: "codex" })),
    projects.length > 0 && field(t("project"), h("select", { name: "project", id: "pair-project" },
      h("option", { value: "" }, t("all")), projects.map((p) => h("option", { value: p.slug, key: p.slug }, p.name || p.slug)))),
    h("button", { type: "submit", class: "btn main", disabled: !csrf }, t("tokens.code")));
}

export default (page) => {
  const tokens = page.read("/api/tokens", { shape: TOKENS, every: 30_000 });
  let csrf = null;
  getSession().then((info) => { csrf = info.csrf; page.redraw(); }).catch(() => {});
  return () => [
    heading(t("nav.tokens")),
    section(t("tokens.pair"), pairing(page, csrf)),
    loaded(tokens, (data) => [
      section(t("tokens.waiting"), data.waiting.length > 0 && [h("p", { class: "soft" }, t("tokens.waiting.hint")), waiting(data.waiting)]),
      data.stored.length ? section(t("tokens.stored"), stored(data.stored)) : !data.waiting.length && empty(t("tokens.none")),
    ]),
  ];
};
