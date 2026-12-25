// Addresses of the console for things the server names.

import { PLATFORMS } from "./ui.js";

/** The agent page for an item: `agent:<name>` or `<block>:<routine|captain|dot>:<id>`. */
export function agentHref(id) {
  const [block, kind, ...rest] = id.split(":");
  const page = (name) => `/agents/${encodeURIComponent(name)}`;
  if (block === "agent" && kind) return page(kind);
  return ["routine", "captain", "dot"].includes(kind) && rest.length ? page(`${kind}:${block}:${rest.join(":")}`) : null;
}

export const sourceHref = (item) => (PLATFORMS.includes(item.kind) ? `/connections/${item.kind}` : null);

export const conversationHref = (handle) => `/inbox/${encodeURIComponent(handle)}`;
