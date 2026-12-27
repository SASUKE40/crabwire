// Passkeys of the owner.

import { del, forgetSession, path, post } from "./api.js";
import { h } from "./dom.js";
import { t } from "./i18n.js";
import { list, maybe, any, shape, str } from "./shape.js";
import { button, confirmRemoval, field, formDialog, input, save, section, time } from "./ui.js";

const ADDRESS = "/auth/passkeys";
const KEYS = list(shape({ id: str, name: str, created_at: any, last_used_at: maybe(any) }));

const decode = (text) => Uint8Array.from(atob(text.replaceAll("-", "+").replaceAll("_", "/")), (c) => c.charCodeAt(0));
const encode = (buffer) =>
  btoa(String.fromCharCode(...new Uint8Array(buffer))).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");

async function add(name) {
  const { publicKey } = await post("/auth/passkey/register/options");
  publicKey.challenge = decode(publicKey.challenge);
  publicKey.user.id = decode(publicKey.user.id);
  for (const known of publicKey.excludeCredentials ?? []) known.id = decode(known.id);
  const made = await navigator.credentials.create({ publicKey })
    .catch(() => { throw Object.assign(new Error("passkey"), { code: "passkey_failed" }); });
  const credential = {
    id: made.id, rawId: encode(made.rawId), type: made.type,
    response: { clientDataJSON: encode(made.response.clientDataJSON), attestationObject: encode(made.response.attestationObject) },
  };
  await save(post("/auth/passkey/register/verify", { credential, name }), t("saved"), ADDRESS);
  forgetSession();
}

const addDialog = () => formDialog(t("passkey.add"),
  field(t("name"), input("name", { value: t("passkey"), required: true, maxlength: 100, autofocus: true })), t("passkey.add"), (v) => add(v.name.trim()));

async function remove(key) {
  if (!(await confirmRemoval(t("remove.ask", { name: key.name }), t("remove")))) return;
  await save(del(path`/auth/passkeys/${key.id}`), t("removed"), ADDRESS);
  forgetSession();
}

/** The passkey part of the settings; nothing on a server without the feature. */
export function passkeys(page) {
  const read = page.read(ADDRESS, { shape: KEYS, stale: 60_000 });
  if ([404, 405].includes(read.error?.status)) return null;
  return section(t("passkeys"), read.data?.length > 0 && h("ul", { class: "rows" }, read.data.map((key) =>
    h("li", { key: key.id }, h("div", {}, h("b", {}, key.name), h("small", {}, t("project.fact.created"), " ", time(key.created_at)),
      key.last_used_at && h("small", {}, t("used"), " ", time(key.last_used_at)), button(t("remove"), () => remove(key), { kind: "danger small" }))))),
  h("div", { class: "actions" }, button(t("passkey.add"), addDialog, { icon: "plus", disabled: !window.PublicKeyCredential })));
}
