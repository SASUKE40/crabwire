// Names of agents for people. A mailbox is called "grok-bot"; the page says "Grok Bot".

const SPELLED = {
  ai: "AI", api: "API", bb: "BB", chatgpt: "ChatGPT", ci: "CI", cli: "CLI", deepseek: "DeepSeek", dsh: "DeepSeek", github: "GitHub", grokbot: "Grok Bot",
  mcp: "MCP", openclaw: "OpenClaw", opencode: "OpenCode", pr: "PR",
};
const MAILBOX = /^[a-z0-9]+(-[a-z0-9]+)*$/;
/** What the server adds when several apps have the same name: enough of it stays to tell them apart. */
const ADDED = /-(?=[0-9a-f]*\d)([0-9a-f]{4})[0-9a-f]{8}(-\d+)?$/;

/** A mailbox name in capitals. Names that people wrote, with spaces or capitals, stay as they are. */
export function titled(name) {
  if (!MAILBOX.test(name ?? "")) return name;
  const [, tail, count = ""] = ADDED.exec(name) ?? [];
  const words = name.replace(ADDED, "").split("-").map((word) => SPELLED[word] ?? word[0].toUpperCase() + word.slice(1));
  return [...words, tail && tail + count].filter(Boolean).join(" ");
}

/** The mailbox name for what somebody typed. */
export const mailbox = (typed) => typed.trim().toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "");
