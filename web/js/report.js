// The issue report: a prefilled form on GitHub that the owner sends, or does not.

import { get, path, post, query } from "./api.js";
import { h } from "./dom.js";
import { t } from "./i18n.js";
import { any, bool, list, maybe, shape, str } from "./shape.js";
import { button, code, dialog, field, form, outside, select, toast } from "./ui.js";

const DRAFT = shape({ id: any, notice: maybe(str), title: maybe(str) });
const REPORT = shape({ repo_url: maybe(str), diagnostics: shape({ text: str }), drafts: list(DRAFT) });
const MADE = shape({ url: str, trimmed: bool, diagnostics: any });
/** What only the draft of an agent fills in. A person writes in one box. */
const EXTRA = ["summary", "expected", "steps", "notes"];

/** The first line, cut at a word. */
const titleFrom = (text) => {
  const line = text.trim().split("\n")[0];
  return line.length <= 80 ? line : `${line.slice(0, 80).replace(/\s+\S*$/, "")}…`;
};
const where = () => `Page: /${location.pathname.split("/")[1]}`;

const textOf = (diagnostics) => (typeof diagnostics === "string" ? diagnostics : diagnostics?.text ?? "");
const close = (draft) => post(path`/api/issue-report/drafts/${draft.id}/close`).catch((error) => {
  if (error.status !== 404) throw error;
});

/** `draft` is the id of the draft to start from, `notice` what went wrong. */
export async function openReport({ draft: wanted, notice } = {}) {
  let info;
  try {
    info = await get(query("/api/issue-report", { notice }), { shape: REPORT });
  } catch {
    return toast(t("report.unavailable"), { bad: true });
  }
  let { drafts } = info;
  let draft = drafts.find((d) => String(d.id) === wanted) ?? (notice && drafts.find((d) => d.notice === notice)) ?? drafts[0] ?? null;
  let trimmed = null;

  const submit = async (values, done) => {
    // Opened by the click itself: a tab opened after the answer would be blocked.
    const tab = window.open("", "_blank");
    try {
      const body = { title: draft?.title || titleFrom(values.what_happened), what_happened: values.what_happened.trim(), notes: where() };
      for (const name of EXTRA) if (values[name]?.trim()) body[name] = values[name].trim();
      if (notice) body.notice = notice;
      if (draft) body.draft_id = draft.id;
      const made = await post("/api/issue-report/url", body, { shape: MADE });
      if (!made.url.startsWith("https://github.com/")) throw Object.assign(new Error("url"), { code: "unsafe_link" });
      if (tab) {
        tab.opener = null;
        tab.location.replace(made.url);
      }
      if (draft) await close(draft);
      if (made.trimmed || !tab) return made;
    } catch (error) {
      tab?.close();
      throw error;
    }
    done();
    return null;
  };

  return dialog(t("report"), (done, redraw) => {
    if (trimmed) {
      return [h("p", {}, t(trimmed.trimmed ? "report.trimmed" : "report.blocked")), trimmed.trimmed && code(textOf(trimmed.diagnostics) || info.diagnostics.text, t("report.copy")),
        h("div", { class: "actions" }, outside(t("report.open"), trimmed.url, "main"), button(t("close"), () => done(), { kind: "quiet" }))];
    }
    const choose = (id) => { draft = drafts.find((d) => String(d.id) === id) ?? null; redraw(); };
    const dismiss = async () => {
      await close(draft);
      drafts = drafts.filter((d) => d !== draft);
      draft = null;
      redraw();
    };
    const area = (name, props) => field(t(`report.${name}`), h("textarea", { name, dir: "auto", rows: 2, maxlength: 4000, value: draft?.[name] ?? "", ...props }));
    return [
      drafts.length > 0 && h("div", { class: "row" },
        select([["", t("report.blank")], ...drafts.map((d) => [String(d.id), d.title || d.notice || `#${d.id}`])], draft ? String(draft.id) : "", choose, { "aria-label": t("report.drafts") }),
        draft && button(t("report.dismiss"), dismiss, { kind: "quiet" })),
      h("div", { key: draft?.id ?? "blank" }, form([
        area("what_happened", { class: "letter", autofocus: true, required: true }),
        ...EXTRA.filter((name) => draft?.[name]).map((name) => area(name)),
        h("details", {}, h("summary", {}, t("report.diagnostics")), h("pre", {}, info.diagnostics.text)),
      ], t("report.open"), async (values) => {
        trimmed = await submit(values, done);
        if (trimmed) redraw();
      })),
    ];
  }, { wide: true });
}
