// Addresses of the console for things the server names.

import { PLATFORMS } from "./ui.js";
import { said } from "./i18n.js";
import { titled } from "./names.js";

/** The agent page for an item: `agent:<name>` or `<block>:<routine|captain|dot>:<id>`. */
export function agentHref(id) {
  const [block, kind, ...rest] = id.split(":");
  const page = (name) => `/agents/${encodeURIComponent(name)}`;
  if (block === "agent" && kind) return page(kind);
  return ["routine", "captain", "dot"].includes(kind) && rest.length ? page(`${kind}:${block}:${rest.join(":")}`) : null;
}

export const sourceHref = (item) => (PLATFORMS.includes(item.kind) ? `/connections/${item.kind}` : null);

export const conversationHref = (handle) => `/inbox/${encodeURIComponent(handle)}`;

/** The name of an end of a route or a member of a project: agents have theirs in capitals. */
export const nameOfEnd = (item) => (agentHref(item.id) ? titled : (name) => name)(said(item, "label"));

/** What else there is to say about it: not its name once more. */
export function detailOfEnd(item) {
  const detail = said(item, "detail");
  return detail && titled(detail) !== nameOfEnd(item) ? detail : null;
}

/** Only pages of this kind may be opened for the credential. */
export function safeClaim(text) {
  const url = URL.canParse(text ?? "") ? new URL(text) : null;
  const local = url && ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
  const secure = url && (url.protocol === "https:" || (url.protocol === "http:" && local));
  return secure && /^\/(routines\/)?claim\//.test(url.pathname) ? url.href : null;
}
