// "Connect": prompts that let an agent set itself up.

import { h } from "./dom.js";
import { t } from "./i18n.js";
import { icon } from "./icons.js";
import { any, dict, list, maybe, shape, str } from "./shape.js";
import { PLATFORMS, avatar, code, copier, dialog, loaded, outside, platformName, section } from "./ui.js";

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

/** The prompt for a personal agent: how it signs in, then the guide of the server, or the general steps where there is none. */
function personalPrompt(name, title, { any, prompts }) {
  const whole = any?.prompt ?? "";
  if (!prompts[name]) {
    const named = whole.replace('what="mcp-client"', `what="mcp-client" and choose={"agent": "${name}"}`);
    return `${named} If ${title} has no way to add an MCP server, stop and tell me.`;
  }
  return `${whole.split(" Then call connect")[0]}\n\n${prompts[name]}`.trim();
}

const readPrompt = (title, text) =>
  dialog(title, () => [h("pre", { tabindex: 0 }, text), h("div", { class: "actions" }, copier(text, t("copy"), { wide: true }))], { wide: true });

/** The view of every app that can be connected. Copying a prompt fills in the address of this server. */
export function setup(page, agents) {
  const options = { shape: SETUP, stale: 60_000 };
  return () => loaded([page.read("/api/agents/setup", options), agents], (data, known) => {
    const origin = data.public_origin ?? location.origin;
    const fill = (text) => text.replace(EXAMPLES, origin);
    const names = [
      ...known.keys.map((k) => k.agent), ...known.keys.map((k) => k.client), ...(known.clients ?? []).map((c) => c.agent),
      ...known.routines.map((r) => (/grok/.test(r.block) ? "grok-bot" : "claude-project")),
      ...(known.dots.length ? ["dots", "dot"] : []), ...(known.captains.length ? ["captain", "capy"] : []),
    ];
    const tile = ([name, text, title = titleOf(name, text), mine]) => h("li", { key: name }, avatar(name),
      copier(fill(text), title, { wide: true }),
      names.some((known) => known === name || mine?.test(known)) && h("span", { class: "tick", title: t("agents.connected") }, icon("check"), h("span", { class: "sr" }, t("agents.connected"))),
      h("button", { type: "button", class: "ghost", "aria-label": `${t("read")}: ${title}`, title: t("read"),
        onclick: () => readPrompt(title, fill(text)) }, icon("more")));
    const group = (title, found) => section(title, found.length > 0 && h("ul", { class: "tiles" }, found.map(tile)));
    const personal = new Set(PERSONAL.map(([name]) => name));
    const place = ([name]) => (COMMON.indexOf(name) + COMMON.length + 1) % (COMMON.length + 1);
    const others = Object.entries(data.prompts).filter(([name]) => !personal.has(name)).sort((a, b) => place(a) - place(b));
    const { chatgpt } = data;
    return [
      data.any && h("div", { class: "prompt" }, h("p", {}, fill(data.any.prompt)), copier(fill(data.any.prompt), t("copy"), { wide: true })),
      group(t("setup.first"), PERSONAL.map(([name, title, mine]) => [name, personalPrompt(name, title, data), title, mine])),
      group(t("setup.third"), others.filter(([name]) => !SOURCES.includes(name))),
      group(t("setup.sources"), others.filter(([name]) => SOURCES.includes(name))),
      section("ChatGPT", chatgpt?.connector_url && [
        code(chatgpt.connector_url, t("copy.address")), chatgpt.instruction && h("p", {}, chatgpt.instruction),
        outside(t("open"), chatgpt.plugins_url),
      ]),
      section(t("setup.coding"), data.coding_agents?.length > 0 && data.coding_agents.map((agent) =>
        h("details", { key: agent.id }, h("summary", {}, avatar(agent.id), capital(agent.id.replaceAll("-", " "))),
          agent.where && h("small", {}, agent.where), agent.snippet && code(fill(agent.snippet), `${t("copy")}: ${capital(agent.id.replaceAll("-", " "))}`),
          agent.instruction && h("p", {}, agent.instruction)))),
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
