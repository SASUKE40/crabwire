// Lists that grow page by page. What was loaded stays while the console is open, so that coming back finds it again.

import { get } from "./api.js";
import { t } from "./i18n.js";
import { button } from "./ui.js";

const further = new Map();

/** The rows of a list so far and, when there are more, the button that loads them. `first` is the live first page. */
export function paged(page, address, first, { rows, next, param, check, id }) {
  const more = further.get(address);
  const seen = new Set(first[rows].map(id));
  const all = [...first[rows], ...(more?.items ?? []).filter((row) => !seen.has(id(row)))];
  const from = more ? more.next : first[next];
  const load = async () => {
    const mark = address.includes("?") ? "&" : "?";
    const got = await get(`${address}${mark}${param}=${encodeURIComponent(from)}`, { shape: check });
    // The first page moves on as rows arrive, so its rows are kept too.
    further.set(address, { items: [...all, ...got[rows]], next: got[next] });
    page.redraw();
  };
  const known = from !== null && from !== undefined;
  return [all, known && button(t("more"), load, { key: "next", kind: "quiet" })];
}

/** Changes rows that only a further page holds. */
export function amend(prefix, change) {
  for (const [address, { items }] of further) if (address.startsWith(prefix)) items.forEach(change);
}
export function forget(prefix) {
  for (const address of [...further.keys()]) if (address.startsWith(prefix)) further.delete(address);
}
