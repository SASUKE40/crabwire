// The route map of a project, drawn as a switchboard: sources on the left, agents on the right, a cord per route.

import { h } from "./dom.js";
import { arrow, said, t } from "./i18n.js";
import { agentHref, sourceHref } from "./links.js";
import { avatar, lamp, registrant, time } from "./ui.js";

/** One cord per pair of ends; a reply along the same way makes it a two-way cord. */
function cords(routes) {
  const found = new Map();
  for (const route of routes) {
    const reply = route.direction === "reply";
    const [left, right] = reply ? [route.to, route.from] : [route.from, route.to];
    const id = `${left.id} ${right.id}`;
    const cord = found.get(id) ?? { id, left, right, route: null, reply: null };
    cord[reply ? "reply" : "route"] = route;
    found.set(id, cord);
  }
  return [...found.values()];
}

const unique = (ends) => [...new Map(ends.map((end) => [end.id, end])).values()];

const end = (side, state) => (item) => {
  const href = agentHref(item.id) ?? sourceHref(item);
  const name = [avatar(said(item, "label"), item.avatar_url, agentHref(item.id) ? "agent" : "place", item.kind), h("span", {}, said(item, "label"))];
  return h("li", { key: item.id }, href ? h("a", { href }, name) : h("span", { class: "end" }, name),
    h("span", { class: "port" }, side === "right" && lamp(state(item)), h("i", { class: "jack", "data-jack": `${side} ${item.id}` })));
};

function draw(board, all) {
  const svg = board.querySelector("svg");
  const box = board.getBoundingClientRect();
  if (!box.width) return;
  const jacks = new Map([...board.querySelectorAll("[data-jack]")].map((el) => [el.dataset.jack, el.getBoundingClientRect()]));
  const middle = (r) => [r.left + r.width / 2 - box.left, r.top + r.height / 2 - box.top];
  svg.setAttribute("viewBox", `0 0 ${box.width} ${box.height}`);
  svg.replaceChildren(...all.flatMap((cord, i) => {
    const [x1, y1] = middle(jacks.get(`left ${cord.left.id}`));
    const [x2, y2] = middle(jacks.get(`right ${cord.right.id}`));
    const [bend, sag] = [(x2 - x1) * 0.45, Math.min(46, (x2 - x1) * 0.16)];
    const line = `M${x1} ${y1}C${x1 + bend} ${y1 + sag} ${x2 - bend} ${y2 + sag} ${x2} ${y2}`;
    const off = (cord.route ?? cord.reply).state === "off" ? " idle" : "";
    return [
      h("path", { d: line, class: "shade" }),
      h("path", { d: line, class: `cord cord${i % 5}${off}` }),
      h("circle", { cx: x1, cy: y1, r: 5, class: `plug cord${i % 5}` }),
      h("circle", { cx: x2, cy: y2, r: 5, class: `plug cord${i % 5}` }),
    ];
  }));
}

export function board(routes) {
  const all = cords(routes);
  const state = (item) => all.find((c) => c.right.id === item.id && c.route)?.route.state;
  const after = (el) => {
    el.$cords = all;
    el.$watch ??= new ResizeObserver(() => draw(el, el.$cords));
    el.$watch.observe(el);
    draw(el, all);
  };
  return [
    h("div", { class: "board", after, key: "board" }, h("svg", { "aria-hidden": "true" }),
      h("ul", { "aria-label": t("project.sources") }, unique(all.map((c) => c.left)).map(end("left"))),
      h("ul", { "aria-label": t("nav.agents") }, unique(all.map((c) => c.right)).map(end("right", state)))),
    h("ul", { class: "legend", "aria-label": t("routes"), key: "legend" }, all.map((c, i) => {
      const route = c.route ?? c.reply;
      return h("li", { key: c.id }, h("i", { class: `swatch cord${i % 5}` }),
        h("span", {}, c.route
          ? [said(c.left, "label"), c.reply ? " ⇄ " : arrow(), said(c.right, "label")]
          : [said(c.right, "label"), arrow(), said(c.left, "label")]),
        h("small", {}, [route.delivery, route.by && (registrant(route.by.identity) ?? said(route.by, "label"))].filter(Boolean).join(" · "),
          route.at && [" ", time(route.at)]));
    })),
  ];
}
