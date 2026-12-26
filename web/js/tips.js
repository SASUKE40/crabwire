// Tips: the name of a mark or button under the pointer, and what is wrong with a field. They stand in for the ones of
// the browser. An element has a tip by its `title`, which `h` keeps as `data-tip`.

import { h } from "./dom.js";
import { t } from "./i18n.js";
import { icon } from "./icons.js";

const GAP = 9;
const EDGE = 8;
const WAIT = 350;

const tip = h("div", { class: "tip", popover: "manual" });
let owner = null;
let wrong = false;
let timer = 0;
let hidden = 0;

function place() {
  if (!owner?.isConnected) return hide();
  const at = owner.getBoundingClientRect();
  const [width, height] = [tip.offsetWidth, tip.offsetHeight];
  const middle = wrong ? at.left + Math.min(at.width / 2, width / 2) : at.left + at.width / 2;
  const left = Math.max(EDGE, Math.min(middle - width / 2, document.documentElement.clientWidth - width - EDGE));
  const [over, under] = [at.top - GAP - height, at.bottom + GAP];
  const below = wrong ? under + height <= innerHeight - EDGE || over < EDGE : over < EDGE;
  tip.classList.toggle("below", below);
  tip.style.left = `${left}px`;
  tip.style.top = `${below ? under : over}px`;
  tip.style.setProperty("--at", `${Math.max(14, Math.min(middle - left, width - 14))}px`);
}

function show(el, text, bad = false) {
  clearTimeout(timer);
  if (tip.matches(":popover-open")) tip.hidePopover();
  [owner, wrong] = [el, bad];
  tip.className = bad ? "tip bad" : "tip";
  tip.setAttribute("role", bad ? "alert" : "tooltip");
  tip.replaceChildren(...[bad && icon("alert"), h("span", {}, text)].filter(Boolean));
  // What is outside an open dialog cannot be read out.
  (el.closest("dialog") ?? document.body).append(tip);
  tip.showPopover();
  place();
}

function hide() {
  clearTimeout(timer);
  if (!owner) return;
  owner = null;
  hidden = performance.now();
  if (tip.isConnected) tip.hidePopover();
}

// ---- Names ----

/** The text for an element, unless it is already there to read. */
function nameOf(el) {
  const text = el?.dataset.tip;
  return text && (el.textContent !== text || el.querySelector(".sr") || el.scrollWidth > el.clientWidth) ? text : null;
}

/** The element with a tip under the pointer. The link of a row or card covers what else is in it. */
function under({ target, clientX, clientY }) {
  const near = target.closest("[data-tip]");
  const around = near ? null : target.closest("a, button")?.closest("tr, article, li");
  return near ?? (around && document.elementsFromPoint(clientX, clientY).map((el) => el.closest("[data-tip]")).find((el) => el && around.contains(el))) ?? null;
}

let aimed = null;

function point(event) {
  if (event.pointerType !== "mouse" || wrong && owner) return;
  const el = under(event);
  if (el === aimed) return;
  aimed = el;
  hide();
  const text = nameOf(el);
  if (text) timer = setTimeout(() => el.isConnected && show(el, text), performance.now() - hidden < 200 ? 0 : WAIT);
}

// ---- Fields ----

function problem(el) {
  const { validity: v, min, max } = el;
  if (v.badInput) return t("field.number");
  if (v.valueMissing) return el.matches("select") ? t("field.choose") : t("field.missing");
  if (v.rangeUnderflow || v.rangeOverflow) return min && max ? t("field.range", { min: Number(min), max: Number(max) }) : t("field.invalid");
  if (v.stepMismatch) return t("field.whole");
  return el.dataset.rule ?? t("field.invalid");
}

let first = null;

/** The browser tells every wrong field in turn; the first one gets the tip. */
function refuse(event) {
  event.preventDefault();
  if (first) return;
  first = event.target;
  setTimeout(() => {
    const el = first;
    first = null;
    el.focus();
    if (el.isConnected && !el.validity.valid) show(el, problem(el), true);
  });
}

export function mountTips() {
  document.addEventListener("invalid", refuse, true);
  document.addEventListener("input", ({ target }) => {
    if (target !== owner || !wrong) return;
    if (target.validity.valid) hide();
    else if (tip.textContent !== problem(target)) show(target, problem(target), true);
  });
  document.addEventListener("focusin", ({ target }) => {
    if (target === owner) return;
    if (target.matches(":user-invalid")) show(target, problem(target), true);
    else if (nameOf(target) && target.matches(":focus-visible")) show(target, nameOf(target));
    else if (owner) hide();
  });
  document.addEventListener("focusout", ({ target }) => { if (target === owner) hide(); });
  document.addEventListener("pointerover", point);
  document.addEventListener("pointermove", point, { passive: true });
  document.addEventListener("pointerdown", () => { if (!wrong) hide(); });
  document.addEventListener("keydown", (event) => { if (event.key === "Escape") hide(); });
  document.addEventListener("scroll", () => { if (owner) (wrong ? place : hide)(); }, { capture: true, passive: true });
  addEventListener("resize", () => { if (owner) place(); });
}
