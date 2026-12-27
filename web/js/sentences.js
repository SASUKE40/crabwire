// Audit rows in words.

import { h } from "./dom.js";
import { has, rich, t } from "./i18n.js";
import { titled } from "./names.js";

const OUTCOMES = { refused: "refused", error: "failed", failed: "failed", duplicate: "duplicate", dropped: "dropped", queued: "queued" };

/** Actions whose target is an agent, by its bare name. */
const ABOUT_AGENTS = /^(agent_|connect_|routine_|register$|send$|delegate$|fire$|reply$|listen_note$|owner_delivery$)/;

const words = (code) => code.replaceAll("_", " ");
const strong = (text) => h("b", {}, text);

/** What the row is about. Structured metadata wins; older rows have only their texts. */
function subject(row) {
  const m = row.metadata ?? {};
  const said = m.target_label ?? m.target_name ?? m.agent ?? (row.target || row.destination || "");
  const agent = /^agent:(.+)$/.exec(said)?.[1];
  return agent || ABOUT_AGENTS.test(row.action) ? titled(agent ?? said) : said;
}

/** One row as a sentence. An unknown action is its name, target and outcome. */
export function sentence(row) {
  const outcome = OUTCOMES[row.outcome];
  const about = subject(row);
  const key = `audit.${row.action}`;
  if (!has(key)) {
    const other = row.outcome && row.outcome !== "ok" && ` (${words(row.outcome)})`;
    return [words(row.action), about && [" ", strong(about)], other];
  }
  const m = row.metadata ?? {};
  const args = {
    target: strong(about), place: strong(row.destination || about), from: strong(m.from_scope ?? "?"),
    to: strong(m.to_scope ?? about), cap: m.turn_cap ?? "",
  };
  const said = about || !/\{target\}/.test(t(key)) ? rich(key, args) : words(row.action);
  return outcome ? rich(`audit.is.${outcome}`, { what: h("span", {}, said) }) : said;
}

/** The reason or addition stored with a row, when it says more than the sentence. */
export function remark(row) {
  const detail = (row.detail ?? row.excerpt)?.replace(/^"([^"]*)"$/, "$1");
  if (!detail || detail === row.target || detail === row.outcome) return null;
  return /^[a-z]+(_[a-z]+)+$/.test(detail) ? words(detail) : detail;
}
