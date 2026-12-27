// Requests to the server and the shared copy of what it said.

import { bool, maybe, num, shape, str } from "./shape.js";

class ApiError extends Error {
  constructor(status, code, detail) {
    super(code);
    Object.assign(this, { status, code, detail });
  }
}

const SESSION = shape({
  signed_in: bool, via: maybe(str), csrf: maybe(str), methods: shape({ passkeys: num, access: bool }),
});
const SESSION_AGE = 60_000;
let session = null;
let left = false;

/** Goes to the sign-in page and comes back here afterwards. */
function signOutHere() {
  if (left) return;
  left = true;
  location.assign(`/login?next=${encodeURIComponent(location.pathname + location.search)}`);
}

export async function getSession(fresh = false) {
  if (fresh || !session || Date.now() - session.at > SESSION_AGE) {
    session = { at: Date.now(), info: send("GET", "/auth/session", { shape: SESSION }) };
    session.info.catch(() => { session = null; });
  }
  const info = await session.info;
  if (!info.signed_in) signOutHere();
  return info;
}

export const forgetSession = () => { session = null; };

const VERSION = new URL(import.meta.url).pathname.split("/").at(-3);
let newer = null;

/** Whether the server has other pages than these. Once per version: starting over twice would not help. */
export function outdated() {
  if (!newer || newer === VERSION) return false;
  try {
    if (sessionStorage.getItem("crabwire-pages") === newer) return false;
    sessionStorage.setItem("crabwire-pages", newer);
    return true;
  } catch {
    return false;
  }
}

/** One request. `body` is JSON unless `type` says otherwise; `as` is `json` (default), `text` or `blob`. */
export async function send(method, path, { body, type, as = "json", shape: check, signal } = {}) {
  const accept = { json: "application/json", text: "text/markdown", blob: "application/zip" }[as];
  const headers = { accept };
  if (method !== "GET") headers["x-csrf-token"] = (await getSession()).csrf ?? "";
  if (body !== undefined) headers["content-type"] = type ?? "application/json";
  let res;
  try {
    res = await fetch(path, {
      method, headers, signal, body: body === undefined || type ? body : JSON.stringify(body),
      credentials: "same-origin", redirect: "error", cache: "no-store",
    });
  } catch (error) {
    if (signal?.aborted) throw error;
    throw new ApiError(0, "offline");
  }
  newer = res.headers.get("x-crabwire-pages") ?? newer;
  if (!res.ok) await refuse(res);
  if (res.status === 204) return null;
  if (as !== "json") return as === "text" ? res.text() : res.blob();
  const data = await res.json().catch(() => { throw new ApiError(res.status, "unreadable"); });
  const wrong = check?.(data, "answer");
  if (wrong) {
    console.error(`${method} ${path}: unexpected ${wrong}`);
    throw new ApiError(res.status, "unreadable");
  }
  return data;
}

async function refuse(res) {
  const said = await res.json().catch(() => ({}));
  const code = typeof said.error === "string" ? said.error : "request_failed";
  if (res.status === 401 && code === "signed_out") signOutHere();
  if (code === "csrf") session = null;
  throw new ApiError(res.status, code, typeof said.detail === "string" ? said.detail : undefined);
}

export const get = (path, options) => send("GET", path, options);
export const post = (path, body, options) => send("POST", path, { body, ...options });
export const put = (path, body) => send("PUT", path, { body });
export const patch = (path, body) => send("PATCH", path, { body });
export const del = (path) => send("DELETE", path);

/** A path with escaped segments: path`/api/agents/${name}/access`. */
export const path = (parts, ...values) =>
  parts.reduce((all, part, i) => all + encodeURIComponent(values[i - 1] ?? "") + part);

export function query(base, params) {
  const filled = Object.entries(params).filter(([, v]) => v !== null && v !== undefined && v !== "");
  const text = new URLSearchParams(filled).toString();
  return text ? `${base}?${text}` : base;
}

// ---- Shared reads ----

const reads = new Map();

/** The last answer of one address, kept while the console is open and refreshed for whoever shows it. */
class Read {
  constructor(address) {
    this.address = address;
    this.users = new Set();
    this.at = 0;
    this.data = undefined;
    this.error = null;
    this.running = null;
  }

  get age() {
    return Date.now() - this.at;
  }

  load(options) {
    this.running ??= this.fetch(options).finally(() => {
      this.running = null;
      for (const user of this.users) user();
    });
    return this.running;
  }

  async fetch({ shape: check, retry = true }) {
    const final = (error) => !retry || error.code === "signed_out" || (error.status >= 400 && error.status < 500);
    try {
      this.data = await get(this.address, { shape: check })
        .catch((error) => { if (final(error)) throw error; return get(this.address, { shape: check }); });
      this.error = null;
    } catch (error) {
      this.error = error;
    }
    this.at = Date.now();
  }
}

/** Shows an address to `changed`. Options: `shape`, `every` (ms), `stale` (ms before a focus reloads it), `retry`,
 *  `background` (also poll in a hidden tab). `stop` ends it. */
export function watch(address, changed, options = {}) {
  const { every, stale = 15_000, background = false } = options;
  const read = reads.get(address) ?? new Read(address);
  reads.set(address, read);
  read.options = options;
  read.users.add(changed);
  if (read.data === undefined || read.age > Math.min(stale, 5000)) read.load(options);
  const focus = () => { if (!document.hidden && read.age > stale) read.load(options); };
  const timer = every && setInterval(() => { if (background || !document.hidden) read.load(options); }, every);
  addEventListener("focus", focus);
  document.addEventListener("visibilitychange", focus);
  const stop = () => {
    clearInterval(timer);
    removeEventListener("focus", focus);
    document.removeEventListener("visibilitychange", focus);
    read.users.delete(changed);
  };
  return {
    get data() { return read.data; },
    get error() { return read.error; },
    get at() { return read.at; },
    set: (data) => { read.data = data; for (const user of read.users) user(); },
    reload: () => read.load(options),
    stop,
  };
}

/** Reloads what is on screen and forgets the rest of the addresses that start with one of `prefixes`. */
export async function changed(...prefixes) {
  const touched = [...reads.values()].filter((read) => prefixes.some((p) => read.address.startsWith(p)));
  await Promise.all(touched.map(async (read) => {
    if (!read.users.size) return reads.delete(read.address);
    // An answer that is on its way may be older than the change.
    await read.running;
    return read.load(read.options);
  }));
}
