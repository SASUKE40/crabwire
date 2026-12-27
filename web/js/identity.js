// Name and picture of a bot, for itself and per space.

import { path, post } from "./api.js";
import { h } from "./dom.js";
import { t } from "./i18n.js";
import { any, bool, list, maybe, shape, str } from "./shape.js";
import { avatar, button, confirmRemoval, errorText, field, input, loaded, outside, section, select, toast, toggle } from "./ui.js";

const LOOK = shape({
  name: maybe(str), icon_url: maybe(str), can_edit: bool, can_edit_icon: maybe(bool), permissions_url: maybe(str), overridden: maybe(bool),
  post_every_agent: maybe(bool),
});
const IDENTITY = shape({ block: str, platform: str, identity: LOOK, spaces: list(shape({ id: str, name: maybe(any), identity: LOOK })) });
const LONGEST = { discord: 32, telegram: 64, slack: 80 };
const ICON = /^\/avatars\/(?:crabwire|bot-[0-9a-f]{48})\.png$/;
const BYTES = 2 * 1024 * 1024;
const SIDE = 2048;

const bad = (code) => Object.assign(new Error(code), { code });

/** Checks a picture and returns it as base64. */
async function read(file) {
  if (!["image/png", "image/jpeg", "image/webp"].includes(file.type) || file.size > BYTES) throw bad("invalid_icon");
  const picture = await createImageBitmap(file).catch(() => { throw bad("invalid_icon"); });
  const fits = picture.width <= SIDE && picture.height <= SIDE;
  picture.close();
  if (!fits) throw bad("invalid_icon");
  const url = await new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(reader.result);
    reader.onerror = () => reject(bad("invalid_icon"));
    reader.readAsDataURL(file);
  });
  return { url, icon: url.slice(url.indexOf(",") + 1) };
}

/** Edits stay here, one draft per space, until they are saved. */
export function identity(page, block) {
  const address = path`/api/bot-identities/${block}`;
  const drafts = new Map();
  let space = "";
  let file;
  return () => {
    const live = page.read(address, { shape: IDENTITY, stale: 60_000, retry: false });
    if (live.error?.status === 404) return null;
    return section(t("identity"), loaded(live, (data) => {
      const look = data.spaces.find((s) => s.id === space)?.identity ?? data.identity;
      const draft = drafts.get(space) ?? {};
      const edit = (change) => { drafts.set(space, { ...draft, ...change }); page.redraw(); };
      const send = async (body) => {
        try {
          live.set(await post(address, { ...(space && { space }), ...body }, { shape: IDENTITY }));
        } catch (error) {
          if (error.code !== "missing_permission") throw error;
          return toast(errorText(error), { bad: true, action: look.permissions_url && { label: t("permissions"), run: () => window.open(look.permissions_url, "_blank", "noopener") } });
        }
        drafts.delete(space);
        toast(t("saved"));
        page.redraw();
      };
      const reset = async () => { if (await confirmRemoval(t("identity.reset.ask"), t("identity.reset"))) await send({ reset: true }); };
      const shown = draft.url ? h("img", { class: "face", src: draft.url, alt: "" })
        : ICON.test(look.icon_url ?? "") ? h("img", { class: "face", src: look.icon_url, alt: "" }) : avatar(look.name ?? block);
      const name = draft.name ?? look.name ?? "";
      const shortest = data.platform === "discord" && !space ? 2 : 1;
      const longest = LONGEST[data.platform] ?? 80;
      const body = { ...(draft.name !== undefined && { name: name.trim() }), ...(draft.icon && { icon: draft.icon }) };
      return [
        data.spaces.length > 0 && select([["", t("identity.bot")], ...data.spaces.map((s) => [s.id, s.name || s.id])], space,
          (value) => { space = value; page.redraw(); }, { "aria-label": t("scope") }),
        h("div", { class: "row face-row" }, shown,
          field(t("name"), input("bot-name", { value: name, maxlength: longest, disabled: !look.can_edit, oninput: (e) => edit({ name: e.currentTarget.value }) }))),
        look.post_every_agent !== undefined && look.post_every_agent !== null &&
          toggle(t("identity.every"), look.post_every_agent, (on) => send({ post_every_agent: on })),
        h("input", { type: "file", accept: "image/png,image/jpeg,image/webp", hidden: true, after: (el) => { file = el; }, onchange: (event) => {
          const [chosen] = event.currentTarget.files;
          event.currentTarget.value = "";
          if (chosen) read(chosen).then(edit).catch((error) => toast(errorText(error), { bad: true }));
        } }),
        h("div", { class: "actions" },
          button(t("save"), () => send(body), { kind: "main", disabled: !Object.keys(body).length || [...name.trim()].length < shortest }),
          (look.can_edit_icon ?? look.can_edit) && button(t("identity.picture"), () => file.click()),
          drafts.has(space) && button(t("discard"), () => { drafts.delete(space); page.redraw(); }, { kind: "quiet" }),
          look.overridden && button(t("identity.reset"), reset, { kind: "quiet" }),
          !look.can_edit && outside(t("permissions"), look.permissions_url)),
      ];
    }));
  };
}
