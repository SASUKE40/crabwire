// Markdown of agents, people and notes as elements. The text can come from strangers: HTML stays text, pictures become
// links, only web addresses become links, and a link that shows something else than its address also names its host.
// Line breaks and spaces are kept, so that a log or a poem still looks like one.

import { h } from "./dom.js";

const DEEPEST = 6;
const WORD = /[\p{L}\p{N}]/u;
const ESCAPED = /[!-/:-@[-`{-~]/;
const LINK = /!?\[([^[\]\n]{0,300})\]\(<?(https?:\/\/[^\s()<>]*(?:\([^\s()<>]*\)[^\s()<>]*)*)>?(?:\s"[^"\n]{0,200}")?\)/iy;
const ADDRESS = /https?:\/\/[^\s<>"')\]]*[^\s<>"')\].,;:!?*_~`]/iy;
const FENCE = /^ {0,3}(`{3,}|~{3,})([^`]*)$/;
const HEADING = /^ {0,3}(#{1,6})(?=\s)/;
const RULE = /^ {0,3}([-*_])(?:[ \t]*\1){2,}[ \t]*$/;
const QUOTE = /^ {0,3}> ?/;
const ITEM = /^([ \t]*)([-*+]|\d{1,9}[.)])[ \t]/;
const TASK = /^\[([ xX])\] /;
const DASHES = /^:?-+:?$/;

// ---- Within a line ----

function anchor(address, label) {
  let url;
  try {
    url = new URL(address);
  } catch {
    return label ?? address;
  }
  const plain = label === null && !url.username && !url.password;
  return [h("a", { href: address, target: "_blank", rel: "noopener noreferrer" }, label ?? address), !plain && h("small", {}, ` (${url.host})`)];
}

/** Where a run of exactly `mark` closes, else -1. */
function closing(text, mark, from) {
  const [sign] = mark;
  for (let at = text.indexOf(mark, from); at >= 0; ) {
    let end = at;
    while (text[end] === sign) end++;
    const after = text[end] ?? "";
    const fits = sign === "`" ? end - at === mark.length
      : /\S/.test(text[at - 1]) && end - at >= mark.length && (mark.length > 1 || end - at !== 2) && (sign === "~" || !WORD.test(after));
    if (fits) return sign === "`" ? at : end - mark.length;
    at = text.indexOf(mark, end);
  }
  return -1;
}

const TAGS = { "**": "strong", __: "strong", "~~": "del", "*": "em", _: "em" };

function inline(text, depth = 0, links = true) {
  const out = [];
  const open = new Set(); // marks that do not close any more; looked for once only
  let plain = "";
  const put = (...found) => {
    out.push(plain, ...found);
    plain = "";
  };
  for (let at = 0; at < text.length; ) {
    const sign = text[at];
    if (sign === "\\" && ESCAPED.test(text[at + 1] ?? "")) {
      plain += text[at + 1];
      at += 2;
      continue;
    }
    if (sign === "`") {
      let end = at;
      while (text[end] === "`") end++;
      const mark = text.slice(at, end);
      const close = open.has(mark) ? -1 : closing(text, mark, end);
      if (close < 0) {
        open.add(mark);
        plain += mark;
        at = end;
        continue;
      }
      const code = text.slice(end, close);
      put(h("code", {}, /^ .*[^ ].* $/s.test(code) ? code.slice(1, -1) : code));
      at = close + mark.length;
      continue;
    }
    if (links && (sign === "[" || sign === "!")) {
      LINK.lastIndex = at;
      const found = LINK.exec(text);
      if (found) {
        put(anchor(found[2], found[1].trim() ? inline(found[1], depth + 1, false) : null));
        at = LINK.lastIndex;
        continue;
      }
    }
    if (links && (sign === "h" || sign === "H") && !WORD.test(text[at - 1] ?? "")) {
      ADDRESS.lastIndex = at;
      const found = ADDRESS.exec(text);
      if (found) {
        put(anchor(found[0], null));
        at = ADDRESS.lastIndex;
        continue;
      }
    }
    if ((sign === "*" || sign === "_" || sign === "~") && depth < DEEPEST) {
      let end = at;
      while (text[end] === sign) end++;
      const mark = end - at >= 2 ? sign + sign : sign;
      const starts = TAGS[mark] && end - at <= 3 && /\S/.test(text[end] ?? " ") && !WORD.test(text[at - 1] ?? "");
      const close = starts && !open.has(mark) ? closing(text, mark, end) : -1;
      if (close > 0) {
        put(h(TAGS[mark], {}, inline(text.slice(at + mark.length, close), depth + 1, links)));
        at = close + mark.length;
        continue;
      }
      if (starts) open.add(mark);
      plain += text.slice(at, end);
      at = end;
      continue;
    }
    plain += sign;
    at++;
  }
  put();
  return out;
}

// ---- Lines ----

const blank = (line) => !line.trim();
const indentOf = (line) => line.length - line.trimStart().length;
const outdent = (line, most) => line.slice(Math.min(indentOf(line), most));

function cells(line) {
  const row = line.trim().replace(/^\|/, "");
  const found = [""];
  for (let at = 0; at < row.length; at++) {
    if (row[at] === "\\" && row[at + 1] === "|") {
      found[found.length - 1] += "|";
      at++;
    } else if (row[at] === "|") found.push("");
    else found[found.length - 1] += row[at];
  }
  if (found.length > 1 && blank(found.at(-1))) found.pop();
  return found.map((cell) => cell.trim());
}

function tableAt(lines, at) {
  if (!lines[at].includes("|") || !lines[at + 1]?.includes("-")) return null;
  const ends = cells(lines[at + 1]);
  const head = cells(lines[at]);
  return ends.length === head.length && ends.every((cell) => DASHES.test(cell)) ? head : null;
}

/** Whether a line ends the paragraph before it. "1986. What a year" does not. */
const starts = (lines, at) => {
  const line = lines[at];
  const item = ITEM.exec(line);
  return FENCE.test(line) || HEADING.test(line) || RULE.test(line) || QUOTE.test(line) || (item && (item[2].length === 1 || parseInt(item[2], 10) === 1))
    || tableAt(lines, at) !== null;
};

function heading(line, marks) {
  let text = line.trim().slice(marks).trim();
  let end = text.length;
  while (text[end - 1] === "#") end--;
  if (/\s/.test(text[end - 1] ?? " ")) text = text.slice(0, end).trim();
  return h(`h${Math.min(marks + 2, 6)}`, {}, inline(text));
}

/** Reads a list from `at`. Returns it and the line after it. */
function listAt(lines, at, depth) {
  const [, , first] = ITEM.exec(lines[at]);
  const base = indentOf(lines[at]);
  const kind = first.at(-1);
  const items = [];
  let inside = 0;
  for (; at < lines.length; at++) {
    const line = lines[at];
    if (blank(line)) {
      let next = at + 1;
      while (next < lines.length && blank(lines[next])) next++;
      const mark = next < lines.length && ITEM.exec(lines[next]);
      const goes = next < lines.length && (indentOf(lines[next]) > base + 1 || (mark && mark[2].at(-1) === kind && !RULE.test(lines[next])));
      if (!goes) break;
      items.at(-1).push("");
      continue;
    }
    const mark = ITEM.exec(line);
    if (mark && indentOf(line) <= base + 1) {
      if (mark[2].at(-1) !== kind || RULE.test(line)) break;
      inside = mark[0].length;
      items.push([line.slice(inside)]);
    } else if (indentOf(line) > base + 1) items.at(-1).push(outdent(line, inside));
    else if (items.at(-1).at(-1) !== "" && !starts(lines, at)) items.at(-1).push(line);
    else break;
  }
  const row = (item) => {
    const task = TASK.exec(item[0]);
    if (!task) return h("li", {}, blocks(item, depth + 1));
    const done = task[1] !== " ";
    return h("li", { class: "task" }, h("input", { type: "checkbox", checked: done, disabled: true }), h("div", {}, blocks([item[0].slice(4), ...item.slice(1)], depth + 1)));
  };
  const number = parseInt(first, 10);
  const list = Number.isNaN(number) ? h("ul", {}, items.map(row)) : h("ol", { start: number === 1 ? null : number }, items.map(row));
  return [list, at];
}

function blocks(lines, depth) {
  const out = [];
  for (let at = 0; at < lines.length; ) {
    const line = lines[at];
    if (blank(line)) {
      at++;
      continue;
    }
    const fence = FENCE.exec(line);
    if (fence) {
      const code = [];
      const ends = (text) => {
        const mark = text.trim();
        return mark.length >= fence[1].length && indentOf(text) < 4 && [...mark].every((sign) => sign === fence[1][0]);
      };
      for (at++; at < lines.length && !ends(lines[at]); at++) code.push(outdent(lines[at], indentOf(line)));
      at++;
      out.push(h("pre", { tabindex: 0 }, h("code", {}, code.join("\n"))));
      continue;
    }
    const marks = HEADING.exec(line)?.[1].length;
    if (marks) {
      out.push(heading(line, marks));
      at++;
      continue;
    }
    if (RULE.test(line)) {
      out.push(h("hr"));
      at++;
      continue;
    }
    if (depth < DEEPEST && QUOTE.test(line)) {
      const quoted = [];
      for (; at < lines.length && QUOTE.test(lines[at]); at++) quoted.push(lines[at].replace(QUOTE, ""));
      out.push(h("blockquote", {}, blocks(quoted, depth + 1)));
      continue;
    }
    if (depth < DEEPEST && ITEM.test(line)) {
      const [list, next] = listAt(lines, at, depth);
      out.push(list);
      at = next;
      continue;
    }
    const head = tableAt(lines, at);
    if (head) {
      const rows = [];
      for (at += 2; at < lines.length && !blank(lines[at]) && lines[at].includes("|"); at++) rows.push(cells(lines[at]));
      out.push(h("div", { class: "scroll", tabindex: 0 }, h("table", {},
        h("thead", {}, h("tr", {}, head.map((cell) => h("th", { scope: "col" }, inline(cell))))),
        h("tbody", {}, rows.map((row) => h("tr", {}, head.map((_, i) => h("td", {}, inline(row[i] ?? "")))))))));
      continue;
    }
    const text = [line];
    for (at++; at < lines.length && !blank(lines[at]) && !starts(lines, at); at++) text.push(lines[at]);
    out.push(h("p", {}, inline(text.join("\n"))));
  }
  return out;
}

export const markdown = (text) => blocks(text.replace(/\r\n?/g, "\n").split("\n"), 0);
