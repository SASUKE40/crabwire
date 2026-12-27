// Copies of the notes in Notion and Google Drive.

import { post } from "./api.js";
import { h } from "./dom.js";
import { t } from "./i18n.js";
import { any, bool, list, maybe, num, shape, str } from "./shape.js";
import { avatar, button, code, confirmRemoval, dialog, field, form, input, lamp, loaded, platformName, save, section, time, toast } from "./ui.js";

const ADDRESS = "/api/memory/cloud";
const CLOUD = shape({
  services: list(shape({ service: str, connected: bool, ready: bool, busy: bool, url: maybe(str), notes: num, last_success_at: any, last_error: maybe(str) })),
  redirect_uri: maybe(str),
});
const GOOGLE = "https://console.cloud.google.com";
/** Pages where the owner signs in, and pages with the copies. */
const HOSTS = /^https:\/\/(mcp\.notion\.com|accounts\.google\.com|(www\.|app\.)?notion\.(so|com)|drive\.google\.com)\//;
const outside = (href, text) => h("a", { href, target: "_blank", rel: "noopener noreferrer" }, text);

async function signIn(service, client = {}) {
  const { url } = await post(`${ADDRESS}/${service}/connect`, client);
  if (!HOSTS.test(url)) throw Object.assign(new Error("link"), { code: "unsafe_link" });
  location.assign(url);
}

/** Google wants every server to have its own client, made once. */
const introduce = (redirect) => dialog(platformName("drive"), () => [
  h("ol", { class: "steps" },
    h("li", {}, outside(`${GOOGLE}/apis/library/drive.googleapis.com`, t("cloud.api"))),
    h("li", {}, outside(`${GOOGLE}/auth/clients/create`, t("cloud.client")), h("small", {}, t("cloud.redirect")), code(redirect))),
  form([field(t("cloud.id"), input("client_id", { required: true, maxlength: 500 })),
    field(t("cloud.secret"), input("client_secret", { type: "password", required: true, maxlength: 500 }))], t("agents.connect"), (v) => signIn("drive", v)),
]);

export function cloud(page) {
  const came = page.params.get("cloud");
  if (came) {
    toast(t(came === "refused" ? "cloud.refused" : "connection.connected"), { bad: came === "refused" });
    history.replaceState(history.state, "", "/memory?view=backup");
  }
  let busy = false;
  const row = (redirect) => (s) => {
    const name = platformName(s.service);
    const stop = async () => {
      if (await confirmRemoval(t("cloud.stop.ask", { name }), t("cloud.stop"), t("cloud.stop.text"))) await save(post(`${ADDRESS}/${s.service}/disconnect`), null, ADDRESS);
    };
    const again = s.last_error?.includes("sign-in");
    return h("li", { key: s.service }, h("div", {},
      h("span", { class: "pick" }, avatar(s.service, null, "place", s.service), h("b", {}, name)),
      s.connected && !s.busy && s.last_error && h("small", { class: "bad", title: s.last_error }, t(again ? "cloud.signin" : "cloud.failed")),
      s.connected && (s.busy ? h("small", {}, t("cloud.busy")) : !s.last_error && [h("small", {}, t("project.notes", { count: s.notes })), time(s.last_success_at)]),
      s.connected && lamp(s.last_error ? "fault" : "on"),
      h("span", { class: "does" },
        s.connected && HOSTS.test(s.url ?? "") && h("a", { class: "btn small", href: s.url, target: "_blank", rel: "noopener noreferrer" }, t("open")),
        s.connected && !again && button(t("backup.now"), () => save(post(`${ADDRESS}/${s.service}/copy`), null, ADDRESS), { kind: "small", disabled: s.busy }),
        (!s.connected || again) && button(t("agents.connect"), () => (s.ready ? signIn(s.service) : introduce(redirect)), { kind: "small", disabled: !redirect }),
        s.connected && button(t("cloud.stop"), stop, { kind: "small danger" }))));
  };
  return () => {
    const read = page.read(ADDRESS, { shape: CLOUD, every: busy ? 2000 : 30_000 });
    const working = Boolean(read.data?.services.some((s) => s.busy));
    if (working !== busy) {
      busy = working;
      page.redraw();
    }
    return section(t("cloud"), loaded(read, (d) => h("ul", { class: "rows" }, d.services.map(row(d.redirect_uri)))));
  };
}
