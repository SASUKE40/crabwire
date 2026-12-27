// Every agent on its line: a rail with a jack each, a cord to the logo, and a lamp that is lit once it has called.

import { h } from "./dom.js";
import { t } from "./i18n.js";
import { icon } from "./icons.js";
import { titled } from "./names.js";
import { avatar, lamp } from "./ui.js";

const jack = () => h("svg", { class: "socket", viewBox: "-22 -22 48 50", "aria-hidden": "true" },
  h("circle", { class: "cast", cx: 3, cy: 5, r: 19 }), h("circle", { class: "brass-low", r: 18 }),
  h("path", { class: "brass", d: "M12.7 12.7A18 18 0 1 1 12.7-12.7 22 22 0 0 1 12.7 12.7Z" }),
  h("path", { class: "brass-high", d: "M-12-7A14 14 0 0 1-3-13.5" }), h("circle", { class: "hole", r: 9 }));

/** A plug seen from its side, with the tip out. */
const tip = (at) => h("g", { class: "loose-end", transform: at },
  h("path", { class: "brass-low", d: "M-7-3H7V10H-7Z" }), h("path", { class: "brass", d: "M-1-3H7V10H-1Z" }),
  h("path", { class: "grip-low", d: "M-9 10H9V29L5 39H-5L-9 29Z" }), h("path", { class: "grip", d: "M-1 10H9V28H-1Z" }));

/** The same plug all the way in: its collar covers the hole and the cord turns down. */
const seated = () => h("g", { class: "seated" },
  h("path", { class: "shade", d: "M29 4a15 15 0 0 0 4 13V30l5 9h8l6-9V14Z" }),
  h("path", { class: "grip-low", d: "M27 1a13 13 0 0 1 26 0c0 4-2 8-4 11V29L45 39H35L31 29V12C29 9 27 5 27 1Z" }),
  h("path", { class: "grip", d: "M40-12A13 13 0 0 1 53 1c0 4-2 8-4 11V28H40Z" }),
  h("circle", { class: "grip-low", cx: 40, cy: 1, r: 7.5 }), h("path", { class: "shine", d: "M32-3.5A9.5 9.5 0 0 1 38-8" }));

const straight = (end) =>
  [h("path", { class: "cast", d: `M46 34V${end}` }), h("path", { class: "low", d: `M40 30V${end}` }), h("path", { class: "high", d: `M41.5 30V${end}` })];
const wire = (kind, ...parts) => h("svg", { class: `wire ${kind}`, viewBox: "0 0 80 112", "aria-hidden": "true" }, parts);

/** Plugged in, or hanging beside the logo until the agent calls for the first time. */
const cord = (on) => (on ? wire("on", straight(112), seated()) : wire("",
  h("path", { class: "cast", d: "M44 112C44 78 74 88 71 62" }), h("path", { class: "low", d: "M40 112C40 74 70 84 67 58" }),
  h("path", { class: "high", d: "M41.5 112C41.5 74 71.5 84 68.5 58" }), tip("translate(66 31) rotate(-8)")));

/** The free line plugs itself in before its page opens. */
function plugIn(event) {
  const el = event.currentTarget;
  const plain = event.button === 0 && !event.metaKey && !event.ctrlKey && !event.shiftKey && !event.altKey;
  if (!plain || el.classList.contains("in") || matchMedia("(prefers-reduced-motion: reduce)").matches) return;
  event.preventDefault();
  event.stopPropagation();
  el.classList.add("in");
  setTimeout(() => el.click(), 420);
}

/** `agents` are rows of `all()`. The last jack is free. */
export const lines = (agents) => h("ul", { class: "strand" }, agents.map((agent, i) => {
  const on = agent.state === "on";
  return h("li", { key: agent.id, class: `k${i % 6} n${Math.min(i, 7)}` }, h("a", { href: `/agents/${encodeURIComponent(agent.id)}` },
    lamp(agent.state), jack(), cord(on), avatar(agent.name, agent.picture, "agent", agent.app), h("b", {}, titled(agent.name))));
}), h("li", { key: "free", class: "free" }, h("a", { href: "/agents?view=setup", onclick: plugIn },
  lamp("off", ""), jack(), wire("spare", straight(92), tip("translate(40 0)"), seated()), h("span", { class: "avatar" }, icon("plus")), h("b", {}, t("agents.connect")))));
