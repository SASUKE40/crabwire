// Conversations between agents, people and apps, and what waits for the owner.

import { changed, get, path, post, query } from "../api.js";
import { crab } from "../crab.js";
import { h } from "../dom.js";
import { arrow, has, said, t } from "../i18n.js";
import { titled } from "../names.js";
import { icon } from "../icons.js";
import { markdown } from "../markdown.js";
import { any, bool, list, maybe, num, shape, str } from "../shape.js";
import {
  avatar, button, choice, colour, empty, errorText, failure, field, heading, input, loaded, notFound, platformName,
  project, save, select, time, toast,
} from "../ui.js";
import { conversationHref } from "../links.js";
import { amend, paged } from "../paged.js";
import { answerBox, writer } from "../write.js";
import { PROJECTS } from "./tokens.js";

const CONVERSATION = shape({
  handle: str, title: str, status: maybe(str), open: maybe(bool), unread: bool, updated_at: any, project: maybe(str),
  first_sender: maybe(shape({ kind: maybe(str), name: maybe(str) })), first_target: maybe(str),
});
export const INBOX = shape({
  conversations: list(CONVERSATION), next_cursor: maybe(str), turn_cap: maybe(num),
  pauses: list(shape({ root: str, turns: num, paused_at: any, conversation: maybe(any) })),
  pending_writes: list(shape({ id: any, workspace: maybe(str), text: maybe(str) })),
});
const THREAD = shape({
  conversation: CONVERSATION, cursor: num,
  items: list(shape({ cursor: num, handle: str, kind: maybe(str), at: any, text: maybe(str), from: maybe(shape({})) })),
  partners: list(shape({ agent: str, name: str })),
});

const KINDS = [
  "message", "reply", "final", "watch_digest", "triage_note", "slack_event", "telegram_event", "discord_event", "wechat_event",
  "context", "conversation",
];
const STATUSES = ["sent", "delivered", "answered", "completed", "cancelled"];
const LIMITS = { q: 500, sender: 200, recipient: 200, channel: 200, block: 200, project: 48 };
const FILTERS = ["q", "sort", "sender", "recipient", "block", "channel", "project", "kind", "status", "unread"];
const HIDDEN = ["sender", "recipient", "channel", "block", "project", "kind", "status"];
const NOTICES = { approved: false, rejected: false, "send-failed": true, "decide-refused": true };
const UNDO_MS = 6000;
const MOST = 50;
const PAGE = 100;

/** `owner`, `agent`, `system` or `external`: who may be trusted with what. */
function side(from) {
  if (from.kind === "system") return "system";
  if (from.kind === "owner" || from.trust === "owner" || from.agent === "owner") return "owner";
  return from.agent || from.kind === "agent" ? "agent" : "external";
}

const plainName = (from) => from.label ?? from.user_name ?? from.name ?? from.agent ?? "crabwire";
/** `crabwire` itself keeps its small letter. */
const nameOf = (from) => (side(from) === "agent" ? titled : String)(plainName(from));

/** The title without "Muse asks: " in front: the line above it names both ends. */
function subject(c) {
  const title = said(c, "title");
  const start = `${plainName(c.first_sender ?? {})} asks: `;
  return title.startsWith(start) && title.length > start.length ? title.slice(start.length) : title;
}

/** A state worth a word. That a message was sent or delivered is no news. */
const news = (c) => c.status && !["sent", "delivered"].includes(c.status) && t(`status.${c.status}`);

// ---- The list ----

let typed;

function filterBar(page, params) {
  const change = (values) => {
    const next = new URLSearchParams(location.search);
    for (const [name, value] of Object.entries(values)) value ? next.set(name, value) : next.delete(name);
    page.go(query(location.pathname, Object.fromEntries(next)), { replace: true });
  };
  const typing = (name) => (event) => {
    const { value } = event.currentTarget;
    clearTimeout(typed);
    typed = setTimeout(() => change({ [name]: value.trim() && value }), 300);
  };
  const text = (name) => field(t(`filter.${name}`), input(name, { id: `f-${name}`, maxlength: LIMITS[name], value: params.get(name) ?? "", oninput: typing(name) }));
  const pick = (name, values, label) => field(t(`filter.${name}`), select([["", t("all")], ...values.map((v) => [v, label(v)])],
    params.get(name) ?? "", (value) => change({ [name]: value }), { id: `f-${name}` }));
  const projects = page.read("/api/projects", { shape: PROJECTS, stale: 60_000 }).data?.projects ?? [];
  const active = HIDDEN.filter((name) => params.get(name)).length;
  return h("div", { class: "filters", key: "filters" },
    h("div", { class: "searchbar" }, icon("search"),
      input("q", { type: "search", "aria-label": t("search"), placeholder: t("search"), maxlength: LIMITS.q, value: params.get("q") ?? "", oninput: typing("q") })),
    h("div", { class: "row" },
      choice(t("filter.show"), [["", t("all")], ["1", t("inbox.unread")]], params.get("unread") === "1" ? "1" : "", (v) => change({ unread: v })),
      select([["", t("sort.newest")], ["oldest", t("sort.oldest")]], params.get("sort") ?? "", (v) => change({ sort: v }), { "aria-label": t("sort") })),
    h("details", {}, h("summary", {}, t("filters"), active > 0 && h("b", { class: "count" }, active)),
      h("div", { class: "pair" }, text("sender"), text("recipient"), text("channel"),
        pick("project", projects.map((p) => p.slug), (v) => v), text("block"),
        pick("kind", KINDS, (v) => t(`item.${v}`)), pick("status", STATUSES, (v) => t(`status.${v}`)))),
  );
}

const decide = (write, verb) => async () => {
  const answer = await save(post(path`/api/slack/requests/${write.id}/${verb}`), null, "/api/inbox");
  if (answer.status === "failed") toast(t("notice.send-failed"), { bad: true });
  else toast(t(verb === "approve" ? "notice.approved" : "notice.rejected"));
};

const waitingWrite = (write) => h("li", { class: "ask", key: `w${write.id}` },
  h("p", { class: "small" }, t("write.waits", { who: titled(write.persona || write.sender?.name || write.sender || write.identity || "?") }),
    " ", h("b", {}, write.channel_name || write.name || write.channel || write.action), ` · ${write.workspace}`),
  h("p", { class: "text", dir: "auto" }, write.text), h("p", { class: "small" }, t("tokens.expires"), " ", time(write.expires_at)),
  h("div", { class: "actions" }, button(t("approve"), decide(write, "approve"), { kind: "main" }),
    button(t("reject"), decide(write, "reject"), { kind: "quiet" })));

/** Threads of a chat are paused too, but have no conversation to open. */
const paused = (pause, cap, title) => h("li", { class: "ask", key: `p${pause.root}` },
  h("p", {}, pause.conversation ? h("a", { href: conversationHref(pause.root) }, h("b", {}, title ?? pause.root)) : h("b", {}, pause.root)),
  h("p", { class: "small" }, t("pause.why", { count: pause.turns, cap: cap ?? pause.turns }), " · ", time(pause.paused_at)),
  h("div", { class: "actions" }, button(t("pause.resume"), () =>
    save(post(path`/api/inbox/pauses/${pause.root}/resume`), t("pause.resumed"), "/api/inbox"), { kind: "main" })));

/** What waits for the owner: posts to approve and conversations that stopped. */
export const asking = (data) => {
  const asks = [...data.pending_writes.map(waitingWrite),
    ...data.pauses.map((p) => paused(p, data.turn_cap, data.conversations.find((c) => c.handle === p.root)?.title))];
  return asks.length > 0 && h("ul", { class: "asks", key: "asks" }, asks);
};

/** One line of the list. Without a `state` it is only a link. */
export function conversationRow(c, state) {
  const from = c.first_sender ?? {};
  const unread = c.unread && !state?.held.has(c.handle);
  const mark = (event) => {
    if (event.currentTarget.checked && state.marked.size >= MOST) {
      event.currentTarget.checked = false;
      return toast(t("inbox.most", { count: MOST }));
    }
    state.marked[event.currentTarget.checked ? "add" : "delete"](c.handle);
    state.page.redraw();
  };
  return h("li", { key: c.handle, class: [unread && "unread", state?.fresh.has(c.handle) && "fresh"].filter(Boolean).join(" ") },
    h("a", { href: conversationHref(c.handle) + (state ? location.search : ""), "aria-current": state?.open === c.handle ? "page" : null },
      avatar(nameOf(from), from.avatar_url, side(from), from.agent),
      h("span", { class: "who" }, nameOf(from), arrow(), titled(c.first_target) ?? c.destination), time(c.updated_at),
      h("b", { class: "title" }, subject(c)),
      h("span", { class: "small" }, unread && h("span", { class: "sr" }, t("inbox.unread")),
        c.project && h("span", { class: `project ${colour(c.project)}` }, c.project), news(c))),
    state && unread && h("input", { type: "checkbox", checked: state.marked.has(c.handle), "aria-label": `${t("select")}: ${c.title}`, onchange: mark }));
}

/** Holds a "mark read" back for a moment so that it can be undone. */
function markRead(state, handles) {
  for (const handle of handles) state.held.add(handle);
  state.marked.clear();
  const release = () => { for (const handle of handles) state.held.delete(handle); };
  const work = {
    commit: async () => {
      clearTimeout(work.timer);
      state.waiting.delete(work);
      try {
        await save(post("/api/inbox/actions", { action: "read", handles }), null, "/api/inbox");
        amend("/api/inbox", (c) => { if (handles.includes(c.handle)) c.unread = false; });
      } catch (error) {
        toast(errorText(error), { bad: true });
      }
      release();
      state.page.redraw();
    },
  };
  work.timer = setTimeout(work.commit, UNDO_MS);
  state.waiting.add(work);
  toast(t("inbox.read", { count: handles.length }), { wait: UNDO_MS, action: { label: t("undo"), run: () => {
    clearTimeout(work.timer);
    state.waiting.delete(work);
    release();
    state.page.redraw();
  } } });
  state.page.redraw();
}

function theList(state, read, address) {
  return loaded(read, (data) => {
    const [rows, more] = paged(state.page, address, data, {
      rows: "conversations", next: "next_cursor", param: "cursor", check: INBOX
    });
    // What arrived above a row that was there before is new, and says so once.
    const last = rows.findLastIndex((c) => state.known.has(c.handle));
    rows.forEach((c, i) => { if (i < last && !state.known.has(c.handle)) state.fresh.add(c.handle); });
    for (const c of rows) state.known.add(c.handle);
    const chosen = [...state.marked].filter((handle) => rows.some((c) => c.handle === handle));
    return [
      asking({ ...data, conversations: rows }),
      chosen.length > 0 && h("div", { class: "savebar", key: "bar" }, h("b", { class: "grow" }, t("chosen", { count: chosen.length })),
        button(t("clear"), () => { state.marked.clear(); state.page.redraw(); }, { kind: "quiet" }),
        button(t("inbox.mark"), () => markRead(state, chosen), { kind: "main" })),
      rows.length ? h("ul", { class: "mail", key: "mail" }, rows.map((c) => conversationRow(c, state)))
        : empty(FILTERS.some((name) => new URLSearchParams(location.search).get(name)) ? t("nothing") : t("inbox.none")),
      more,
    ];
  });
}

// ---- One conversation ----

/** Every item of a conversation. A full page may have a next one. */
async function loadThread(handle) {
  let [cursor, items] = [0, []];
  for (;;) {
    const got = await get(query(path`/api/conversations/${handle}`, { cursor, limit: PAGE }), { shape: THREAD });
    items = items.concat(got.items);
    if (got.items.length !== PAGE || got.cursor <= cursor) return { ...got, items };
    cursor = got.cursor;
  }
}

async function readThread({ conversation, items }) {
  if (!conversation.unread) return;
  const last = items.at(-1);
  const upTo = last && { cursor: last.cursor, ...(last.kind === "watch_digest" && last.count !== undefined ? { count: last.count } : {}) };
  await post("/api/inbox/actions", { action: "read", handles: [conversation.handle], ...upTo });
  conversation.unread = false;
  amend("/api/inbox", (c) => { if (c.handle === conversation.handle) c.unread = false; });
  await changed("/api/inbox");
}

function provenance(item, from) {
  const place = [from.workspace ?? from.space, from.channel_name ?? from.repo ?? from.channel, from.topic_name ?? from.topic].filter(Boolean).join(" / ");
  // The picture and the name tell owners and agents apart; only what comes from elsewhere is spelled out.
  const ours = ["owner", "agent"];
  const trust = item.trust ?? from.trust;
  const facts = [
    ours.includes(side(from)) || side(from) === from.kind ? null : t(`side.${side(from)}`),
    from.kind && !ours.includes(from.kind) && (has(`side.${from.kind}`) ? t(`side.${from.kind}`) : platformName(from.kind)), place,
    trust && !["owner", "owner-agent"].includes(trust) && t("item.trust", { level: trust }),
    (from.thread_ts ?? from.thread_id) && t("item.thread", { id: String(from.thread_ts ?? from.thread_id) }),
    (from.message_id ?? from.ts) && t("item.message.id", { id: String(from.message_id ?? from.ts) }),
  ];
  const known = facts.filter(Boolean).join(" · ");
  return (known || item.in_reply_to) && h("p", { class: "provenance" }, known,
    item.in_reply_to && [known && " · ", h("a", { href: `#${item.in_reply_to}`, onclick: jumpTo }, t("item.answers"))]);
}

function jumpTo(event) {
  event.preventDefault();
  const id = event.currentTarget.getAttribute("href").slice(1);
  document.querySelector(`[data-handle="${CSS.escape(id)}"]`)?.scrollIntoView({ block: "center" });
}

const message = (item) => {
  const from = item.from ?? { kind: "system", name: "crabwire" };
  return h("li", { key: `${item.cursor}`, class: `message ${side(from)}`, "data-handle": item.handle },
    avatar(nameOf(from), from.avatar_url, side(from), from.agent),
    h("div", {}, h("header", {}, h("b", {}, nameOf(from)),
      item.kind && !["message", "reply"].includes(item.kind) && h("span", { class: "chip" }, t(`item.${item.kind}`)),
      item.count > 1 && h("span", { class: "chip" }, t("item.count", { count: item.count })), time(item.at)),
    item.text ? h("div", { class: "text", dir: "auto" }, markdown(item.text)) : item.status && h("p", { class: "soft" }, t(`status.${item.status}`)),
    provenance(item, from)));
};

function theThread(state) {
  const { thread, open } = state;
  const back = h("a", { class: "btn quiet back", href: `/inbox${location.search}` }, icon("back"), t("nav.inbox"));
  if (thread.error?.status === 404) return [back, notFound(t("inbox.unknown"))];
  if (thread.error && !thread.data) return [back, failure(thread.error, () => state.load(open))];
  if (!thread.data) return [back, h("div", { class: "waiting" }, h("i"), h("i"), h("i"))];
  const { conversation, items } = thread.data;
  const report = () => import("../report.js").then((m) => m.openReport({ notice: items.at(-1)?.text ?? conversation.title }));
  return [
    h("header", { class: "thread" }, back, h("h2", {}, subject(conversation)),
      h("p", { class: "small" }, project(conversation.project), news(conversation)), conversation.notice && button(t("report"), report, { kind: "small" })),
    h("ol", { class: "messages" }, items.map(message)),
    answerBox(conversation.handle, thread.data.partners, state.chosen, async () => {
      await Promise.all([state.load(open), changed("/api/inbox")]);
      requestAnimationFrame(() => document.querySelector(".message:last-child")?.scrollIntoView({ block: "center", behavior: "smooth" }));
    }),
  ];
}

export default (page) => {
  const state = {
    page, open: undefined, thread: {}, marked: new Set(), held: new Set(), waiting: new Set(), known: new Set(), fresh: new Set(), chosen: {},
    async load(handle) {
      const thread = { at: Date.now(), data: state.thread.handle === handle ? state.thread.data : null, handle };
      state.thread = thread;
      try {
        thread.data = await loadThread(handle);
        thread.error = null;
      } catch (error) {
        thread.error = error;
      }
      page.redraw();
      if (thread.data && state.thread === thread) await readThread(thread.data).catch(() => {});
    },
  };
  // An open conversation takes in what is new.
  const look = () => { if (state.open && !document.hidden && Date.now() - state.thread.at > 9000) state.load(state.open); };
  const timer = setInterval(look, 10_000);
  addEventListener("focus", look);
  page.onEnd(() => {
    clearInterval(timer);
    removeEventListener("focus", look);
    for (const work of [...state.waiting]) work.commit();
  });
  const notice = page.params.get("notice");
  if (notice in NOTICES) {
    toast(t(`notice.${notice}`), { bad: NOTICES[notice] });
    const rest = page.params;
    rest.delete("notice");
    history.replaceState(history.state, "", query("/inbox", Object.fromEntries(rest)));
  }
  return () => {
    const [handle] = page.args;
    const params = page.params;
    const address = query("/api/inbox", Object.fromEntries(FILTERS.map((name) => [name, params.get(name)])));
    if (handle !== state.open) {
      state.open = handle;
      state.chosen = {};
      if (handle) state.load(handle);
    }
    const read = page.read(address, { shape: INBOX, every: handle ? 0 : 30_000 });
    page.title = handle ? state.thread.data?.conversation.title : null;
    return h("div", { class: `split ${handle ? "open" : ""}` },
      h("section", { class: "side", "aria-label": t("conversations") }, heading(t("nav.inbox"), writer(page)), filterBar(page, params), theList(state, read, address)),
      h("section", { class: "content", "aria-label": t("conversation"), key: handle ?? "none" }, handle ? theThread(state) : h("div", { class: "resting" }, crab(128, 128))));
  };
};
