// Copies of the notes: a Git remote and a zip archive.

import { changed, get, post, send } from "./api.js";
import { h } from "./dom.js";
import { date, duration, t } from "./i18n.js";
import { any, bool, maybe, shape, str } from "./shape.js";
import { button, confirm, facts, field, form, input, lamp, loaded, save, section, time, toast, toggle } from "./ui.js";

const BACKUP = shape({
  remote: maybe(str), branch: maybe(str), author_name: maybe(str), author_email: maybe(str), enabled: bool, credential_saved: bool,
  last_success_at: any, last_attempt_at: any, last_commit: maybe(str), last_error: maybe(str), git_available: bool,
});
const ADDRESS = "/api/memory/backup";

/** Which of four hints fits the stored error. */
function hint(error) {
  if (/not found|no repository|does not exist/i.test(error)) return "backup.error.missing";
  if (/credential|auth|denied|permission|key/i.test(error)) return "backup.error.credential";
  if (/branch|reject|fast-forward|diverg|history|commit/i.test(error)) return "backup.error.changed";
  return "backup.error.connection";
}

/** Only pages of this kind may be opened for the credential. */
function safeClaim(text) {
  const url = URL.canParse(text ?? "") ? new URL(text) : null;
  const local = url && ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
  const secure = url && (url.protocol === "https:" || (url.protocol === "http:" && local));
  return secure && /^\/(routines\/)?claim\//.test(url.pathname) ? url.href : null;
}

const counts = (done) => ["created", "updated", "unchanged", "conflict", "skipped"]
  .filter((name) => done[name] > 0 || name === "created").map((name) => `${t(`import.${name}`)} ${done[name] ?? 0}`).join(" · ");

async function download() {
  const blob = await get("/api/memory/export", { as: "blob" });
  const day = new Date().toISOString().slice(0, 10).replaceAll("-", "");
  const href = URL.createObjectURL(blob);
  h("a", { href, download: `crabwire-memory-${day}.zip` }).click();
  setTimeout(() => URL.revokeObjectURL(href), 60_000);
}

export function backup(page) {
  let claim = null;
  let file = null;

  const load = async (event) => {
    const [chosen] = event.currentTarget.files;
    event.currentTarget.value = "";
    if (!chosen) return;
    const done = await send("POST", "/api/memory/import", { body: chosen, type: "application/zip" });
    toast(counts(done), { wait: 12_000 });
    await changed("/api/memory", "/api/board");
  };

  const askLink = async () => {
    // A tab opened later than the click would be blocked.
    const tab = window.open("", "_blank");
    try {
      const made = await post(ADDRESS, { claim: true });
      const href = safeClaim(made.link);
      if (!href) throw Object.assign(new Error("link"), { code: "unsafe_link" });
      claim = { href, until: date(made.link_expires_at) };
      if (tab) {
        tab.opener = null;
        tab.location.replace(href);
      }
    } catch (error) {
      tab?.close();
      throw error;
    }
    page.redraw();
  };
  const tick = setInterval(() => {
    if (!claim) return;
    if (claim.until && claim.until < Date.now()) claim = null;
    page.redraw();
  }, 1000);
  page.onEnd(() => clearInterval(tick));

  const configure = (v) => save(post(ADDRESS, {
    remote: v.remote.trim(), branch: v.branch.trim(), author_name: v.author_name.trim(), author_email: v.author_email.trim(),
  }), t("saved"), ADDRESS);
  const now = () => save(post(`${ADDRESS}/now`), t("backup.done"), ADDRESS);
  const restore = async () => {
    if (!(await confirm(t("backup.restore.ask"), t("backup.restore")))) return;
    toast(counts(await post(`${ADDRESS}/restore`)), { wait: 12_000 });
    await changed("/api/memory", "/api/board");
  };

  let remote = false;
  return () => {
    const read = page.read(ADDRESS, { shape: BACKUP, every: remote ? 3000 : 0 });
    if (Boolean(read.data?.remote) !== remote) {
      remote = !remote;
      page.redraw();
    }
    return loaded(read, (b) => [
      section(t("backup.git"),
        !b.git_available && h("p", { class: "bad" }, t("backup.nogit")),
        b.remote && h("div", { class: "runtime" }, lamp(b.last_error ? "fault" : b.enabled ? "on" : "off", undefined, { words: true }),
          toggle(t("backup.auto"), b.enabled, (on) => save(post(ADDRESS, { enabled: on }), t("saved"), ADDRESS))),
        b.last_error && h("p", { class: "bad", title: b.last_error }, t(hint(b.last_error))),
        b.remote && facts([[t("backup.success"), time(b.last_success_at)], [t("backup.attempt"), time(b.last_attempt_at)],
          [t("backup.commit"), b.last_commit && h("code", {}, b.last_commit.slice(0, 12))], [t("backup.pending"), b.pending_changes || null],
          [t("backup.credential"), b.credential_saved ? time(b.credential_claimed_at) ?? t("yes") : t("no")]]),
        form(h("div", { class: "pair" },
          field(t("backup.remote"), input("remote", { value: b.remote ?? "", placeholder: "https://github.com/you/notes.git", required: true })),
          field(t("backup.branch"), input("branch", { value: b.branch ?? "main", required: true })),
          field(t("backup.author"), input("author_name", { value: b.author_name ?? "", required: true })),
          field(t("backup.email"), input("author_email", { value: b.author_email ?? "", required: true }))), t("save"), configure),
        b.remote && h("div", { class: "actions" }, button(t("backup.enter"), askLink), button(t("backup.now"), now, { disabled: !b.git_available }),
          button(t("backup.restore"), restore, { kind: "danger", disabled: !b.git_available })),
        claim && h("p", { class: "small" }, h("a", { href: claim.href, target: "_blank", rel: "noopener noreferrer" }, t("backup.open")),
          claim.until && ` · ${duration((claim.until - Date.now()) / 1000)}`)),
      section(t("backup.archive"), h("div", { class: "actions" }, button(t("backup.download"), download),
        button(t("backup.upload"), () => file.click()),
        h("input", { type: "file", accept: ".zip,application/zip", hidden: true, after: (el) => { file = el; },
          onchange: (event) => load(event).catch((error) => toast(error.code && / /.test(error.code) ? error.code : t("import.failed"), { bad: true })) }))),
    ]);
  };
}
