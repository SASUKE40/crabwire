// The version that runs here, and the next one.

import { changed, post } from "../api.js";
import { h } from "../dom.js";
import { date, duration, said, t } from "../i18n.js";
import { any, bool, list, maybe, shape, str } from "../shape.js";
import { button, facts, heading, lamp, loaded, outside, section, table, time } from "../ui.js";
import { BOARD } from "./overview.js";

const ABOUT = shape({ version: str, commit: str, build_date: str, blocks: list(shape({ name: str, id: str, version: str })) });
const UPDATE = shape({
  current: str, available: maybe(any), action: maybe(str), reason: maybe(str), can_apply: bool, started: bool, help_url: maybe(str),
});
const HEALTH = shape({ status: str, problems: list(str) });
const REASONS = ["check_failed", "verification_failed", "rolled_back", "apply_failed", "apply_stalled", "idle"];
const ADDRESS = "/api/update";
const DOCS = /^https:\/\/(github\.com\/SASUKE40\/crabwire|sasuke40\.github\.io\/crabwire)([/?#]|$)/i;

const known = (value) => (value === "unknown" ? null : value);
const versionOf = (available) => (typeof available === "object" && available ? available.version : available);

function update(live) {
  return loaded(live, (u) => {
    const next = versionOf(u.available);
    const start = async () => {
      live.set(await post(ADDRESS, undefined, { shape: UPDATE }));
      await changed("/api/about");
    };
    return [
      h("p", { class: "big" }, u.started ? t("update.running") : next ? t("update.available", { version: next }) : t("update.none")),
      REASONS.includes(u.reason) && h("p", { class: u.reason === "idle" ? "" : "bad" }, t(`update.${u.reason}`)),
      !u.can_apply && u.action && h("p", {}, said(u, "action")),
      h("div", { class: "actions" },
        button(next && u.can_apply ? t("update.install") : t("update.check"), start, { kind: next && u.can_apply ? "main" : "", disabled: u.started }),
        DOCS.test(u.help_url ?? "") && outside(t("guide"), u.help_url)),
    ];
  });
}

export default (page) => {
  const about = page.read("/api/about", { shape: ABOUT, stale: Infinity });
  const board = page.read("/api/board", { shape: BOARD, stale: 60_000 });
  let running = false;
  const report = () => import("../report.js").then((m) => m.openReport({}));
  return () => {
    const live = page.read(ADDRESS, { shape: UPDATE, every: running ? 5000 : 0, stale: 60_000 });
    if (Boolean(live.data?.started) !== running) {
      running = !running;
      page.redraw();
    }
    const health = page.read("/api/health", { shape: HEALTH, stale: 60_000 }).data;
    return [
      heading(t("nav.about"), h("div", { class: "actions" }, button(t("report"), report))),
      section(t("health"), health && [lamp(health.status === "ok" ? "on" : "fault", t(`health.${health.status === "ok" ? "ok" : "degraded"}`), { words: true }),
        health.problems.map((problem) => h("p", { class: "bad" }, problem)),
        board.data && facts([[t("host"), board.data.runtime.host], [t("uptime"), duration(board.data.runtime.uptime_seconds)]])]),
      section(t("update"), update(live)),
      loaded(about, (a) => [
        section(t("build"), facts([[t("version"), a.version], [t("commit"), known(a.commit) && h("code", {}, a.commit.slice(0, 12))],
          [t("built"), date(known(a.build_date)) && time(a.build_date, { full: true })]])),
        section(t("blocks"), a.blocks.length > 0 && table([t("name"), t("kind"), t("version")], a.blocks.map((b) => ({ key: b.name, cells: [h("b", {}, b.name), b.id, b.version] })))),
      ]),
    ];
  };
};
