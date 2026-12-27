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

/** Plugged in, or hanging beside the logo until the agent calls for the first time. */
const cord = (on) => h("svg", { class: on ? "wire on" : "wire", viewBox: "0 0 80 112", "aria-hidden": "true" },
  h("path", { class: "cast", d: on ? "M46 34V112" : "M44 112C44 78 74 88 71 62" }),
  h("path", { class: "low", d: on ? "M40 30V112" : "M40 112C40 74 70 84 67 58" }),
  h("path", { class: "high", d: on ? "M41.5 30V112" : "M41.5 112C41.5 74 71.5 84 68.5 58" }),
  h("g", { transform: on ? "translate(40 0)" : "translate(66 31) rotate(-8)" },
    h("path", { class: "brass-low", d: "M-7-3H7V10H-7Z" }), h("path", { class: "brass", d: "M-1-3H7V10H-1Z" }),
    h("path", { class: "grip-low", d: "M-9 10H9V29L5 39H-5L-9 29Z" }), h("path", { class: "grip", d: "M-1 10H9V28H-1Z" })));

/** `agents` are rows of `all()`. The last jack is free. */
export const lines = (agents) => h("ul", { class: "strand" }, agents.map((agent, i) => {
  const on = agent.state === "on";
  return h("li", { key: agent.id, class: `k${i % 6} n${Math.min(i, 7)}` }, h("a", { href: `/agents/${encodeURIComponent(agent.id)}` },
    lamp(agent.state), jack(), cord(on), avatar(agent.name, agent.picture, "agent", agent.app), h("b", {}, titled(agent.name))));
}), h("li", { key: "free", class: "free" }, h("a", { href: "/agents?view=setup" },
  lamp("off", ""), jack(), h("span", { class: "avatar" }, icon("plus")), h("b", {}, t("agents.connect")))));
