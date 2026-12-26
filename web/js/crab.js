// The crab that keeps the switchboard. It hops when it is poked.

import { h } from "./dom.js";

const shape = (d, more) => h("path", { d, ...more });
const eye = (cx, more) => h("circle", { cy: 11, r: 9, cx, ...more });
const line = (d, stroke, width, more) => shape(d, { fill: "none", stroke, "stroke-width": width, "stroke-linecap": "round", ...more });
const muff = (x) => shape(`M${x} 29h1a3 3 0 0 1 3 3v7a3 3 0 0 1-3 3h-1a3 3 0 0 1-3-3v-7a3 3 0 0 1 3-3z`, { fill: "#ffd152" });

const LOW = "#c02a1c", RED = "#f2482e", INK = "#2a0f1c";

function poke(event) {
  const el = event.currentTarget;
  el.classList.remove("poked");
  el.getBoundingClientRect(); // so that a second poke starts over
  el.classList.add("poked");
}

export function crab(width, height, name = "") {
  const el = h("svg", { class: `crab ${name}`, viewBox: "-1 -1 68 56", width, height, "aria-hidden": "true", onclick: poke,
    onanimationend: (event) => event.animationName === "hop" && event.currentTarget.classList.remove("poked") },
    h("g", { class: "whole" },
      line("M12 38 4 47M17 43l-6 9", LOW, 5, { class: "leg left" }), line("M54 38l8 9M49 43l6 9", LOW, 5, { class: "leg right" }),
      line("M24 26V13M42 26V13", LOW, 6),
      shape("M33 21c17 0 26 7 26 16S48 51 33 51 7 46 7 37s9-16 26-16Z", { fill: LOW }),
      shape("M31 21c17 0 24 6 24 14S45 47 31 47 7 44 7 36s7-15 24-15Z", { fill: RED }),
      line("M8 33c4-15 46-15 50 0", INK, 3.4), line("M27 37c5 3 11 1 14-4", INK, 3.4, { class: "calm" }),
      shape("M25 35c5 2 11 1 16-3 1 8-3 12-8 12s-8-4-8-9Z", { fill: INK, class: "glad" }),
      muff(6), muff(59),
      h("g", { class: "calm" }, eye(23, { fill: "#fff" }), eye(43, { fill: "#fff" }),
        h("circle", { cx: 25, cy: 13, r: 4.4, fill: INK }), h("circle", { cx: 45, cy: 13, r: 4.4, fill: INK }),
        shape("M14 11a9 9 0 0 1 18-1Zm20-2a9 9 0 0 1 18-1Z", { fill: RED })),
      h("g", { class: "glad" }, eye(23, { fill: RED }), eye(43, { fill: RED }), line("M18 13c2-5 8-5 10 0M38 13c2-5 8-5 10 0", INK, 3.2))));
  el.$own = true; // a redraw of the page does not stop it
  return el;
}
