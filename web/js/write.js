// Writing to an agent: a new message from anywhere, or the next one in a conversation.

import { changed, get, path, post } from "./api.js";
import { h } from "./dom.js";
import { t } from "./i18n.js";
import { conversationHref } from "./links.js";
import { TARGETS } from "./modes.js";
import { titled } from "./names.js";
import { button, dialog, empty, field, formDialog, link, run, select, toast } from "./ui.js";
import { AGENTS } from "./pages/agents.js";
import { PROJECTS } from "./pages/tokens.js";

const READERS = ["agent", "routine", "captain", "dot"];
const LONGEST = 20_000;

/** Ctrl or Command with Enter sends. */
const quick = (event) => {
  if (event.key !== "Enter" || !(event.metaKey || event.ctrlKey) || event.isComposing) return;
  event.preventDefault();
  event.currentTarget.form.requestSubmit();
};

const textarea = (props) => h("textarea", { name: "text", dir: "auto", required: true, maxlength: LONGEST, "aria-keyshortcuts": "Meta+Enter Control+Enter", onkeydown: quick, ...props });

/** Addresses that somebody reads: the server also lists apps that never connected. */
const connected = ({ keys, clients, static_keys: fixed }) => new Set([...keys.map((x) => x.agent), ...(clients ?? []).map((x) => x.agent), ...(fixed ?? [])]
  .filter((name) => name !== "owner").map((name) => `agent:${name}`));

/** Asks what to say, to `to` when an address is given, and shows the conversation that starts with it. */
async function openWriter(page, to = "") {
  const [{ targets }, { projects }, agents] = await Promise.all([
    get("/api/targets", { shape: TARGETS }), get("/api/projects", { shape: PROJECTS }), get("/api/agents", { shape: AGENTS })]);
  const reachable = connected(agents);
  const readers = targets.filter((x) => READERS.includes(x.kind) && (x.kind !== "agent" || reachable.has(x.address)));
  if (!readers.length) return dialog(t("write.new"), () => empty(t("agents.none"), link(t("agents.connect"), "/agents?view=setup", "main")));
  const known = readers.find((x) => x.address === to) ?? (readers.length === 1 && readers[0]);
  const choices = readers.map((x) => [x.address, titled(x.name)]);
  const sent = await formDialog(t("write.new"), [
    field(t("filter.recipient"), select(known ? choices : [["", t("choose")], ...choices], known?.address ?? "", null, { name: "to", required: true })),
    field(t("item.message"), textarea({ autofocus: Boolean(known), class: "letter" })),
    projects.length > 0 && field(t("project"), select([["", "-"], ...projects.map((p) => [p.slug, p.name || p.slug])], "", null, { name: "project" })),
  ], t("send"), (v) => post("/api/send", { task: v.text, to: v.to, project: v.project || null }));
  if (!sent) return;
  toast(t("write.sent"));
  await changed("/api/inbox");
  if (sent.handle) page.go(conversationHref(sent.handle));
}

export const writer = (page, { to, kind = "" } = {}) => button(t("write.new"), () => openWriter(page, to), { kind, key: "write" });

/** The box under a conversation. `partners` are the agents that can be written to, the likeliest first; `chosen.to` is
 *  the one that was picked. */
export function answerBox(handle, partners, chosen, sent) {
  if (!partners.length) return null;
  const first = partners.find((p) => p.agent === chosen.to) ?? partners[0];
  const submit = async (form) => {
    const { text, to } = Object.fromEntries(new FormData(form));
    await post(path`/api/conversations/${handle}/messages`, { text, to: to ?? first.agent });
    form.reset();
    await sent();
  };
  return h("form", { class: "answer", key: "answer", onsubmit: (event) => {
    event.preventDefault();
    const form = event.currentTarget;
    run(form.querySelector("[type=submit]"), () => submit(form));
  } },
  textarea({ rows: 1, "aria-label": t("item.message"), placeholder: partners.length > 1 ? t("item.message") : t("write.to", { name: titled(first.name) }) }),
  partners.length > 1 && select(partners.map((p) => [p.agent, titled(p.name)]), first.agent, (to) => { chosen.to = to; }, { name: "to", "aria-label": t("filter.recipient") }),
  h("button", { type: "submit", class: "btn main" }, t("send")));
}
