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
const FIRST_PARTY = [
  "claude", "claude-project", "chatgpt", "grok", "grok-bot", "muse", "dots", "dot", "coding-agent", "mcp-client",
  "captain", "gemini", "spark",
];
const SOURCES = [...PLATFORMS, "webhooks", "email", "discourse"];
/** Entries that are no product. */
const SYMBOLS = { "coding-agent": "terminal", "agent-tool": "tool", "cloud-session": "cloud", webhook: "hook" };
const EXAMPLES = /<public_url>|https:\/\/(?:crabwire|hub)\.example\.com/g;

const face = (name) => (SYMBOLS[name] ? h("span", { class: "avatar symbol", "aria-hidden": "true" }, icon(SYMBOLS[name])) : avatar(name));

/** The heading of a prompt. A description starts with a capital here; a one-word name such as "cmux" keeps its form. */
function titleOf(name, text) {
  if (PLATFORMS.includes(name)) return platformName(name);
  const title = /^# (?:Set up |Connect )?(?:an? )?(.+)$/m.exec(text)?.[1] ?? platformName(name);
  return title.includes(" ") ? title[0].toUpperCase() + title.slice(1) : title;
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
    const tile = ([name, text]) => h("li", { key: name }, face(name),
      copier(fill(text), titleOf(name, text), { wide: true }),
      names.includes(name) && h("span", { class: "tick", title: t("agents.connected") }, icon("check"), h("span", { class: "sr" }, t("agents.connected"))),
      h("button", { type: "button", class: "ghost", "aria-label": `${t("read")}: ${titleOf(name, text)}`, title: t("read"),
        onclick: () => readPrompt(titleOf(name, text), fill(text)) }, icon("more")));
    const group = (title, wanted) => {
      const found = Object.entries(data.prompts).filter(([name]) => wanted(name));
      return section(title, found.length > 0 && h("ul", { class: "tiles" }, found.map(tile)));
    };
    const { chatgpt } = data;
    return [
      data.any && h("div", { class: "prompt" }, h("p", {}, fill(data.any.prompt)), copier(fill(data.any.prompt), t("copy"), { wide: true })),
      group(t("setup.first"), (name) => FIRST_PARTY.includes(name)),
      group(t("setup.third"), (name) => !FIRST_PARTY.includes(name) && !SOURCES.includes(name)),
      group(t("setup.sources"), (name) => SOURCES.includes(name)),
      section("ChatGPT", chatgpt?.connector_url && [
        code(chatgpt.connector_url, t("copy.address")), chatgpt.instruction && h("p", {}, chatgpt.instruction),
        outside(t("open"), chatgpt.plugins_url),
      ]),
      section(t("setup.coding"), data.coding_agents?.length > 0 && data.coding_agents.map((agent) =>
        h("details", { key: agent.id }, h("summary", {}, face(agent.id), agent.id),
          agent.where && h("small", {}, agent.where), agent.snippet && code(fill(agent.snippet), `${t("copy")}: ${agent.id}`),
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
