// Languages, messages, plurals and times, on top of i18next. To add a language, write `locales/<tag>.js` with the keys
// of `en.js`, each plural with all forms the language has, and add it to `NAMES` and to the server's `LANGUAGES`.

import i18next from "./vendor/i18next.js";
import en from "../locales/en.js";

export const NAMES = {
  en: "English", "zh-Hans": "简体中文", "zh-Hant": "繁體中文", ja: "日本語", ko: "한국어", es: "Español",
  pt: "Português", fr: "Français", de: "Deutsch", it: "Italiano", nl: "Nederlands", pl: "Polski", ru: "Русский",
  uk: "Українська", tr: "Türkçe", ar: "العربية", hi: "हिन्दी", id: "Bahasa Indonesia", vi: "Tiếng Việt", th: "ไทย",
};
const FROM_THE_RIGHT = ["ar"];
const COOKIE = "crabwire-locale";

const SPACE = "translation";

/** A value of the server that has no message yet reads as words. */
const plain = (key) => key.slice(key.lastIndexOf(".") + 1).replaceAll(/[_-]+/g, " ");

// Keys are flat, and text of agents is only ever a value: it is neither escaped, as it never becomes HTML, nor read.
i18next.init({
  lng: "en", fallbackLng: "en", initAsync: false, resources: { en: { [SPACE]: en } },
  keySeparator: false, nsSeparator: false,
  interpolation: { prefix: "{", suffix: "}", escapeValue: false },
  missingInterpolationHandler: (text, match) => match[0],
  parseMissingKeyHandler: plain,
});

let locale = "en";

/** The supported language a tag stands for. */
function supported(tag) {
  const text = tag.trim().toLowerCase();
  if (!/^[a-z]{2,8}(?:-[a-z0-9]{1,8})*$/.test(text)) return null;
  const [primary, second] = text.split("-");
  if (primary === "zh") return ["hant", "tw", "hk", "mo"].includes(second) ? "zh-Hant" : "zh-Hans";
  return primary in NAMES ? primary : null;
}

function remember(tag) {
  const secure = location.protocol === "https:" ? "; Secure" : "";
  document.cookie = `${COOKIE}=${tag}; Path=/; Max-Age=31536000; SameSite=Lax${secure}`;
}

async function load(tag) {
  try {
    if (!i18next.hasResourceBundle(tag, SPACE)) {
      i18next.addResourceBundle(tag, SPACE, (await import(`../locales/${tag}.js`)).default);
    }
    locale = tag;
  } catch {
    locale = "en";
  }
  await i18next.changeLanguage(locale);
  Object.assign(document.documentElement, { lang: locale, dir: FROM_THE_RIGHT.includes(locale) ? "rtl" : "ltr" });
}

/** Picks the language: `?lang=` (then taken out of the address), the cookie, the browser's list, English. */
export async function start() {
  const url = new URL(location.href);
  const asked = supported(url.searchParams.get("lang") ?? "");
  if (url.searchParams.has("lang")) {
    url.searchParams.delete("lang");
    history.replaceState(history.state, "", url);
  }
  if (asked) remember(asked);
  const cookie = document.cookie.split("; ").find((pair) => pair.startsWith(`${COOKIE}=`));
  const wishes = [asked, cookie?.slice(COOKIE.length + 1), ...navigator.languages];
  await load(wishes.map((tag) => supported(tag ?? "")).find(Boolean) ?? "en");
}

export async function choose(tag) {
  remember(tag);
  await load(tag);
}

export const current = () => locale;

/** The arrow from what is read first to what is read next. */
export const arrow = () => (document.documentElement.dir === "rtl" ? " ← " : " → ");

// ---- Messages ----

const shown = (value) => (typeof value === "number" ? number(value) : value ?? undefined);

/** Arguments go in as `replace`, so that none of them can be an option of i18next. */
const told = (key, args = {}, more) => i18next.t(key, {
  ...more, count: args.count, nest: false,
  replace: Object.fromEntries(Object.entries(args).map(([name, value]) => [name, shown(value)])),
});
const template = (key, args) => told(key, args, { skipInterpolation: true });

export const has = (key) => i18next.exists(key, { count: 1 });

/** A message with its `{placeholders}` filled in. `count` picks the plural form. */
export const t = (key, args) => told(key, args);

/** The rest of each key that starts with `prefix` and whose message has `word` in it, apart from its placeholders. */
export const saying = (prefix, word) => Object.keys(en).filter((key) => key.startsWith(prefix)
  && template(key).replace(/\{\w+\}/g, " ").toLowerCase().includes(word)).map((key) => key.slice(prefix.length));

/** As `t`, for arguments that are elements: returns a list of children. */
export function rich(key, args) {
  return template(key, args).split(/\{(\w+)\}/).map((part, i) => (i % 2 ? shown(args[part]) ?? "" : part));
}

/** A field the server wrote in English, translated when its key and every argument are known. */
export function said(row, field) {
  const [key, args] = [row[`${field}_key`], row[`${field}_args`] ?? {}];
  if (typeof key !== "string" || !has(`server.${key}`)) return row[field];
  const names = [...template(`server.${key}`, args).matchAll(/\{(\w+)\}/g)].map((match) => match[1]);
  const known = names.every((name) => ["string", "number"].includes(typeof args[name]));
  return known ? t(`server.${key}`, args) : row[field];
}

// ---- Numbers and times ----

export const number = (value) => new Intl.NumberFormat(locale).format(value);

/** ISO text or epoch seconds. */
export function date(value) {
  if (value === null || value === undefined || value === "") return null;
  const made = new Date(typeof value === "number" ? value * 1000 : value);
  return Number.isNaN(made.getTime()) ? null : made;
}

export const fullDate = (at) => new Intl.DateTimeFormat(locale, { dateStyle: "full", timeStyle: "medium" }).format(at);

export function ago(at) {
  const minutes = Math.floor((Date.now() - at) / 60000);
  // Clocks of two machines differ a little.
  if (minutes >= -1 && minutes < 1) return t("time.now");
  if (minutes >= 1 && minutes < 1440) {
    const [value, unit] = minutes < 60 ? [minutes, "minute"] : [Math.floor(minutes / 60), "hour"];
    return new Intl.RelativeTimeFormat(locale, { style: "narrow" }).format(-value, unit);
  }
  // Soon: the time of day.
  const parts = minutes < 0 && minutes > -1440 ? { hour: "numeric", minute: "2-digit" } : { month: "short", day: "numeric" };
  return new Intl.DateTimeFormat(locale, parts).format(at);
}

const UNITS = [["day", 86400], ["hour", 3600], ["minute", 60], ["second", 1]];

/** A length of time in its two largest units. */
export function duration(seconds) {
  const parts = [];
  let left = Math.max(0, Math.floor(seconds));
  for (const [unit, size] of UNITS) {
    const value = Math.floor(left / size);
    left -= value * size;
    if (value || (unit === "second" && !parts.length)) {
      parts.push(new Intl.NumberFormat(locale, { style: "unit", unit, unitDisplay: "narrow" }).format(value));
    } else if (parts.length) break;
    if (parts.length === 2) break;
  }
  return parts.join(" ");
}
