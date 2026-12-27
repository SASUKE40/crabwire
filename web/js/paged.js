// Lists in pages. Where somebody was stays while the console is open, so that coming back finds it again.

import { get } from "./api.js";
import { h } from "./dom.js";
import { t } from "./i18n.js";
import { icon } from "./icons.js";
import { run } from "./ui.js";

/** By address: where each page known so far starts, the page that is shown, and its rows when it is not the first. */
const places = new Map();

/** The numbers to offer: all of a few, else the first, the ones around the current and the last, with gaps. */
const offered = (at, count) => [...Array(count).keys()].filter((i) => count <= 5 || i === 0 || i === at || i === at + 1 || i === count - 1);

/** The way to the other pages, when there are several. */
function turner(at, count, open) {
  const step = (to, name, sign) => h("button", { type: "button", class: "ghost", key: name, "aria-label": t(name), title: t(name),
    disabled: to < 0 || to >= count, onclick: (event) => run(event.currentTarget, () => open(to)) }, icon(sign));
  const numbers = offered(at, count).flatMap((i, n, all) => [
    n > 0 && all[n - 1] < i - 1 && h("span", { key: `gap${i}`, "aria-hidden": "true" }, "…"),
    h("button", { type: "button", class: "ghost", key: i, "aria-label": t("page", { number: i + 1 }), "aria-current": i === at ? "page" : null,
      onclick: (event) => i !== at && run(event.currentTarget, () => open(i)) }, String(i + 1)),
  ]);
  return count > 1 && h("nav", { class: "pages", key: "pages", "aria-label": t("pages") },
    step(at - 1, "page.previous", "back"), numbers, step(at + 1, "page.next", "forward"));
}

/** The rows of the page that is shown and, when there are several, the way to the others. `first` is the live first page. */
export function paged(page, address, first, { rows, next, param, check }) {
  const place = places.get(address) ?? { starts: [null], at: 0 };
  const { at, starts } = place;
  const shown = at ? place.items : first[rows];
  const further = at ? place.next : first[next];
  const known = further !== null && further !== undefined;
  const count = known ? Math.max(starts.length, at + 2) : at + 1;

  const open = async (to) => {
    const start = to === at + 1 ? further : starts[to];
    const mark = address.includes("?") ? "&" : "?";
    const got = to ? await get(`${address}${mark}${param}=${encodeURIComponent(start)}`, { shape: check }) : null;
    // Rows that arrive move the pages: what followed the page that is opened may start elsewhere now.
    places.set(address, { at: to, starts: [...starts.slice(0, to), start, ...starts.slice(to + 1)], items: got?.[rows], next: got?.[next] });
    page.redraw();
    document.querySelector(".side")?.scrollTo(0, 0);
    scrollTo(0, 0);
  };
  return [shown, turner(at, count, open)];
}

/** The same for a list that is here as a whole, and that is only a part of its page. */
export function split(page, name, all, size = 10) {
  const count = Math.max(1, Math.ceil(all.length / size));
  const at = Math.min(page.turned?.[name] ?? 0, count - 1);
  const open = (to) => {
    page.turned = { ...page.turned, [name]: to };
    page.redraw();
  };
  return [all.slice(at * size, (at + 1) * size), turner(at, count, open)];
}

/** Changes rows of a page that is not the live one. */
export function amend(prefix, change) {
  for (const [address, { items }] of places) if (address.startsWith(prefix)) items?.forEach(change);
}
export function forget(prefix) {
  for (const address of [...places.keys()]) if (address.startsWith(prefix)) places.delete(address);
}
