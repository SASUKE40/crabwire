// Line icons on a 24-unit grid.

import { h } from "./dom.js";

const PATHS = {
  overview: "M4 4h7v7H4zM13 4h7v7h-7zM4 13h7v7H4zM13 13h7v7h-7z",
  agents: "M12 3v3M6 8h12v10H6zM9.5 12v2M14.5 12v2M3 11v4M21 11v4",
  tokens: "M8 15a4 4 0 1 1 3.5-6H21v4h-2v3h-3v-3h-4.5A4 4 0 0 1 8 15zM8 11h.01",
  inbox: "M4 13 6.5 5h11L20 13v6H4zM4 13h5l1 2.5h4L15 13h5",
  more: "M5 12h.01M12 12h.01M19 12h.01",
  copy: "M9 9h11v11H9zM15 9V4H4v11h5",
  check: "M5 13l5 5L20 7",
  close: "M6 6l12 12M18 6 6 18",
  search: "M11 18a7 7 0 1 0 0-14 7 7 0 0 0 0 14zM16 16l5 5",
  back: "M15 5l-7 7 7 7",
  out: "M8 5H5v14h14v-3M13 5h6v6M19 5l-9 9",
  plus: "M12 5v14M5 12h14",
};

export const icon = (name) =>
  h("svg", { class: "icon", viewBox: "0 0 24 24", "aria-hidden": "true" }, h("path", { d: PATHS[name] }));
