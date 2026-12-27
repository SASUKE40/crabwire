// Line icons on a 24-unit grid.

import { h } from "./dom.js";

const PATHS = {
  overview: "M4 4h7v7H4zM13 4h7v7h-7zM4 13h7v7H4zM13 13h7v7h-7z",
  agents: "M12 3v3M6 8h12v10H6zM9.5 12v2M14.5 12v2M3 11v4M21 11v4",
  projects: "M3 19V5h6l2 3h10v11z",
  inbox: "M4 13 6.5 5h11L20 13v6H4zM4 13h5l1 2.5h4L15 13h5",
  more: "M5 12h.01M12 12h.01M19 12h.01",
  copy: "M9 9h11v11H9zM15 9V4H4v11h5",
  check: "M5 13l5 5L20 7",
  close: "M6 6l12 12M18 6 6 18",
  trash: "M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13M10 11v5M14 11v5",
  search: "M11 18a7 7 0 1 0 0-14 7 7 0 0 0 0 14zM16 16l5 5",
  back: "M15 5l-7 7 7 7",
  forward: "M9 5l7 7-7 7",
  alert: "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18zM12 7.5v5M12 16.2h.01",
  out: "M8 5H5v14h14v-3M13 5h6v6M19 5l-9 9",
  plus: "M12 5v14M5 12h14",
  terminal: "M3 5h18v14H3zM7 9l3 3-3 3M13 15h4",
  tool: "M14.5 9.5 5 19M20 7.5a4.5 4.5 0 0 1-6 4.2A4.5 4.5 0 0 1 16.5 4l-1 3.5 1.5 1.5z",
  cloud: "M7 18a4 4 0 0 1-.5-8 6 6 0 0 1 11.3 1.5A3.3 3.3 0 0 1 17.5 18z",
  hook: "M12 9a3 3 0 1 0 0-6 3 3 0 0 0 0 6zM6 20a3 3 0 1 0 0-6 3 3 0 0 0 0 6zM18 20a3 3 0 1 0 0-6 3 3 0 0 0 0 6zM10.6 8.7l-3 5.7M13.4 8.7l3 5.7M9 17h6",
};

export const icon = (name) =>
  h("svg", { class: /^(back|forward|out)$/.test(name) ? "icon turns" : "icon", viewBox: "0 0 24 24", "aria-hidden": "true" }, h("path", { d: PATHS[name] }));
