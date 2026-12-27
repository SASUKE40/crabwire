// "Connect": prompts that let an agent set itself up.

import { h } from "./dom.js";
import { t } from "./i18n.js";
import { icon } from "./icons.js";
import { post } from "./api.js";
import { any, dict, list, maybe, shape, str } from "./shape.js";
import { PLATFORMS, avatar, button, code, copier, dialog, field, formDialog, input, loaded, outside, platformName, section } from "./ui.js";

const SETUP = shape({
  public_origin: maybe(str), docs_version: str, prompts: dict(str), local_drivers: maybe(list(any)),
  chatgpt: maybe(shape({ connector_url: maybe(str), plugins_url: maybe(str), instruction: maybe(str) })),
  any: maybe(shape({ prompt: str })),
  coding_agents: maybe(list(shape({ id: str, where: maybe(str), snippet: maybe(str), instruction: maybe(str), auth: maybe(str) }))),
});
/** The personal agents, in the order they are shown: name, title, and the names their mailboxes may have. */
const PERSONAL = [
  ["grok-bot", "Grok Bot", /^grok-?bot\b/], ["dots", "Dots", /^(chatgpt-)?dots?\b/], ["muse", "Muse", /^muse\b/i],
  ["duet", "Claude Duet", /^(claude-)?duet\b/], ["hark", "Hark Pro", /^hark\b/],
];
/** What the list of other agents starts with. */
const COMMON = ["claude", "chatgpt", "grok", "claude-project", "coding-agent", "mcp-client"];
const SOURCES = [...PLATFORMS, "webhooks", "email", "discourse"];
const EXAMPLES = /<public_url>|https:\/\/(?:crabwire|hub)\.example\.com/g;

const SMALL = ["a", "an", "in", "of", "the"];
const SPELLED = { cli: "CLI", mcp: "MCP", opencode: "OpenCode" };

/** A name in capitals, "coding agent" as "Coding Agent". Words that have a capital keep their form. */
const capital = (name) => name.split(" ").map((word, i) =>
  SPELLED[word] ?? (i && SMALL.includes(word) ? word : word[0].toUpperCase() + word.slice(1))).join(" ");

/** Names that read better here than the ones in their prompts. */
const SHORT = {
  "claude-project": "Claude Project", dsh: "DeepSeek Harness", cursor: "Cursor Cloud", "amp-cloud": "Amp Cloud", "antigravity-cloud": "Antigravity Cloud",
};

/** The heading of a prompt. */
function titleOf(name, text) {
  if (PLATFORMS.includes(name)) return platformName(name);
  return SHORT[name] ?? capital(/^# (?:Set up |Connect )?(?:an? )?(.+)$/m.exec(text)?.[1] ?? platformName(name));
}

/** Muse has no setting for MCP servers. It makes a connector when it is asked to, and refuses orders to set itself up and to keep listening. */
const CONNECTOR = `Create a custom connector named crabwire for my own server, a remote MCP server: <public_url>/mcp

Use Streamable HTTP with OAuth, and open the sign-in page so that I can approve it. When it is connected, check my crabwire inbox and tell me what is there.`;

/** The prompt for a personal agent: how it signs in, then the guide of the server, or the general steps where there is none. */
function personalPrompt(name, title, { any, prompts }) {
  if (name === "muse") return CONNECTOR;
  const whole = any?.prompt ?? "";
  if (!prompts[name]) {
    const named = whole.replace('what="mcp-client"', `what="mcp-client" and choose={"agent": "${name}"}`);
    return `${named} If ${title} has no way to add an MCP server, stop and tell me.`;
  }
  return `${whole.split(" Then call connect")[0]}\n\n${prompts[name].trim()}\n\n${/Then listen .*/s.exec(whole)?.[0] ?? ""}`.trim();
}

const readPrompt = (title, text) =>
  dialog(title, () => [h("pre", { tabindex: 0 }, text), h("div", { class: "actions" }, copier(text, t("copy"), { wide: true }))], { wide: true });

/** A code for an agent that cannot sign in by itself. It is exchanged for a key once. */
async function pair() {
  const made = await formDialog(t("tokens.pair"), field(t("agent"), input("agent", {
    required: true, pattern: "[a-z0-9][a-z0-9\\-]{0,39}", "data-rule": t("field.agent"), placeholder: "codex", autofocus: true,
  })), t("tokens.code"), (v) => post("/api/pairing/codes", { agent: v.agent, project: null, client: null }));
  if (!made) return;
  await dialog(t("key.new"), () => (made.code ? [code(made.code), h("p", { class: "soft" }, t("key.once"))]
    : h("p", {}, t("key.delivered", { name: made.secret }))));
}

/** The view of every app that can be connected. Copying a prompt fills in the address of this server. */
export function setup(page, agents) {
  const options = { shape: SETUP, stale: 60_000 };
  return () => loaded([page.read("/api/agents/setup", options), agents], (data, known) => {
    const origin = data.public_origin ?? location.origin;
    const fill = (text) => text.replace(EXAMPLES, origin);
    const names = [
      ...known.keys.map((k) => k.agent), ...known.keys.map((k) => k.client), ...(known.clients ?? []).map((c) => c.agent),
      ...known.routines.map((r) => (!/grok/.test(r.block) ? "claude-project" : r.agent === "grok" ? "grok-bot" : r.agent)),
      ...(known.dots.length ? ["dots", "dot"] : []), ...(known.captains.length ? ["captain", "capy"] : []),
    ];
    const tick = (name, mine) => names.some((known) => known === name || mine?.test(known))
      && h("span", { class: "tick", title: t("agents.connected") }, icon("check"), h("span", { class: "sr" }, t("agents.connected")));
    const tile = ([name, text, title = titleOf(name, text), mine]) => h("li", { key: name }, avatar(name),
      copier(fill(text), title, { wide: true }),
      tick(name, mine),
      h("button", { type: "button", class: "ghost", "aria-label": `${t("read")}: ${title}`, title: t("read"),
        onclick: () => readPrompt(title, fill(text)) }, icon("more")));
    const group = (title, found) => section(title, found.length > 0 && h("ul", { class: "tiles" }, found.map(tile)));
    const personal = new Set(PERSONAL.map(([name]) => name));
    const place = ([name]) => (COMMON.indexOf(name) + COMMON.length + 1) % (COMMON.length + 1);
    const others = Object.entries(data.prompts).filter(([name]) => !personal.has(name) && name !== "wake").sort((a, b) => place(a) - place(b));
    const { chatgpt } = data;
    const byHand = [
      ...(chatgpt?.connector_url ? [["chatgpt", "ChatGPT", [
        chatgpt.instruction && h("p", {}, chatgpt.instruction), code(chatgpt.connector_url, t("copy.address")), outside(t("open"), chatgpt.plugins_url)]]] : []),
      ...(data.coding_agents ?? []).map(({ id, where, snippet, instruction }) => {
        const title = capital(id.replaceAll("-", " "));
        return [id, title, [where && h("small", {}, where), snippet && code(fill(snippet), `${t("copy")}: ${title}`), instruction && h("p", {}, instruction)]];
      }),
    ];
    return [
      group(t("setup.first"), PERSONAL.map(([name, title, mine]) => [name, personalPrompt(name, title, data), title, mine])),
      group(t("setup.third"), [...(data.any ? [["any", data.any.prompt, t("setup.any")]] : []), ...others.filter(([name]) => !SOURCES.includes(name))]),
      group(t("setup.sources"), others.filter(([name]) => SOURCES.includes(name))),
      section(t("setup.coding"), code(`${origin}/mcp`, t("copy.address")), h("div", { class: "actions" }, button(t("tokens.code"), pair)), byHand.length > 0 && h("ul", { class: "tiles" }, byHand.map(([name, title, steps]) => h("li", { key: name }, avatar(name),
        h("button", { type: "button", class: "btn", "aria-haspopup": "dialog", onclick: () => dialog(title, () => steps, { wide: true }) }, h("span", {}, title)),
        tick(name), icon("more"))))),
    ];
  });
}

/** The setup prompt of one platform, for a connection that is not there yet. */
export function platformPrompt(page, platform) {
  return loaded(page.read("/api/agents/setup", { shape: SETUP, stale: 60_000 }), (data) => {
    const text = data.prompts[platform] ?? data.any?.prompt;
    if (!text) return null;
    const filled = text.replace(EXAMPLES, data.public_origin ?? location.origin);
    return h("div", { class: "prompt" }, h("pre", {}, filled), copier(filled, t("copy"), { wide: true }));
  });
}
