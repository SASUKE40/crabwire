const byId = (id) => document.getElementById(id);
const say = (text) => { byId("status").textContent = text; };

function destination() {
  const raw = new URLSearchParams(location.search).get("next") ?? "/";
  if (!raw.startsWith("/") || raw.startsWith("//") || /[\\\u0000- \u007f]/.test(raw)) return "/";
  const url = new URL(raw, location.origin);
  return url.origin === location.origin && url.pathname !== "/login" ? raw : "/";
}
const leave = () => location.replace(destination());

const decode = (text) =>
  Uint8Array.from(atob(text.replaceAll("-", "+").replaceAll("_", "/")), (c) => c.charCodeAt(0));
const encode = (buffer) =>
  btoa(String.fromCharCode(...new Uint8Array(buffer))).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");

async function request(path, body, csrf) {
  const headers = { accept: "application/json" };
  if (body !== undefined) headers["content-type"] = "application/json";
  if (csrf) headers["x-csrf-token"] = csrf;
  const res = await fetch(path, {
    method: "POST", headers, body: JSON.stringify(body), redirect: "error", signal: AbortSignal.timeout(15000),
  });
  const data = res.status === 204 ? {} : await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error ?? "failed");
  return data;
}

async function session() {
  const res = await fetch("/auth/session", { headers: { accept: "application/json" }, cache: "no-store" });
  return res.json();
}

function credentialJson(credential, fields) {
  const response = {};
  for (const name of fields) {
    if (credential.response[name]) response[name] = encode(credential.response[name]);
  }
  return { id: credential.id, rawId: encode(credential.rawId), type: credential.type, response };
}

async function usePasskey() {
  const { publicKey } = await request("/auth/passkey/login/options");
  publicKey.challenge = decode(publicKey.challenge);
  const found = await navigator.credentials.get({ publicKey });
  const credential = credentialJson(found, ["clientDataJSON", "authenticatorData", "signature", "userHandle"]);
  await request("/auth/passkey/login/verify", { credential });
}

async function addPasskey(csrf) {
  const { publicKey } = await request("/auth/passkey/register/options", undefined, csrf);
  publicKey.challenge = decode(publicKey.challenge);
  publicKey.user.id = decode(publicKey.user.id);
  for (const known of publicKey.excludeCredentials) known.id = decode(known.id);
  const made = await navigator.credentials.create({ publicKey });
  const credential = credentialJson(made, ["clientDataJSON", "attestationObject"]);
  await request("/auth/passkey/register/verify", { credential, name: byId("passkey-name").value }, csrf);
}

/** Runs one step with its button disabled and reports a failure in words. */
async function attempt(button, step, done, messages) {
  if (button) button.disabled = true;
  say("");
  try {
    await step();
    await done();
  } catch (error) {
    say(messages[error.message] ?? messages.other);
  } finally {
    if (button) button.disabled = false;
  }
}

async function signedIn() {
  const { via, csrf, methods } = await session();
  if (methods.passkeys > 0 || via === "access" || !window.PublicKeyCredential) return leave();
  byId("methods").hidden = true;
  byId("add-passkey").hidden = false;
  say("You are signed in.");
  byId("skip").onclick = leave;
  byId("add").onclick = () =>
    attempt(byId("add"), () => addPasskey(csrf), leave, { other: "The passkey was not added. Try again." });
}

const slow = "Too many tries. Wait ten minutes, then try again.";
const linkMessages = {
  link_used: "This link was already used. Ask for a new one.",
  link_expired: "This link is too old. Ask for a new one.",
  link_invalid: "This link is not valid. Ask for a new one.",
  slow_down: slow,
  other: "The link could not be checked. Reload this page to try again.",
};
const setupMessages = {
  setup_failed: "That code is not right.",
  setup_closed: "Setup is already finished. Reload this page to sign in.",
  slow_down: slow,
  other: "The code could not be checked. Try again.",
};
const passkeyMessages = { slow_down: slow, other: "The passkey did not work. Try again." };

byId("passkey")?.addEventListener("click", (event) =>
  attempt(event.currentTarget, usePasskey, signedIn, passkeyMessages));
byId("setup")?.addEventListener("invalid", (event) => {
  event.preventDefault();
  event.target.focus();
  say("Enter the whole setup code.");
}, true);
byId("setup")?.addEventListener("submit", (event) => {
  event.preventDefault();
  const code = byId("code").value.trim();
  attempt(event.submitter, () => request("/auth/setup", { code }), signedIn, setupMessages);
});

function useFragment() {
  const token = /^#t=([A-Za-z0-9_-]{43})$/.exec(location.hash)?.[1];
  if (location.hash) history.replaceState(null, "", location.pathname + location.search);
  if (token) attempt(null, () => request("/auth/link", { token }), signedIn, linkMessages);
}
useFragment();
// A link opened while this page is shown changes only the fragment.
addEventListener("hashchange", useFragment);
