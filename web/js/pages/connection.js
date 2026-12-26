// One platform: its state, its settings, its channel modes and who answers there.

import { patch, post, query } from "../api.js";
import { h } from "../dom.js";
import { arrow, t } from "../i18n.js";
import { identity } from "../identity.js";
import { answerers, modeTable } from "../modes.js";
import { platformPrompt } from "../setup.js";
import { shape } from "../shape.js";
import {
  PLATFORMS, avatar, button, code, facts, field, form, heading, input, lamp, loaded, notFound, outside, platformName, project, save,
  section, table, time,
} from "../ui.js";
import { CONNECTION, connectionLamp } from "./settings.js";

const EVERY = { lark: 3000, wechat: 1500, imessage: 15_000 };
const CHATS = ["slack", "discord", "telegram", "lark", "matrix"];
/** These can be set up on their page; the prompt for an agent comes second. */
const SELF_SERVICE = ["lark", "wechat"];
const WITH_IDENTITY = ["slack", "discord", "telegram"];

const list = (value) => (Array.isArray(value) ? value : []);
const names = (value) => list(value).map((x) => (typeof x === "object" ? x.name ?? x.id : x)).join(", ");

const bot = (d) => [
  facts([[t("name"), d.bot_name && [avatar(d.bot_name, d.avatar?.url), d.bot_name]], [t("owners"), names(d.owner_ids)],
    [t("identity.picture"), d.avatar && d.avatar.state !== "not_configured" && t(`avatar.${d.avatar.state}`)]]),
  outside(t("invite"), d.invite_url),
];

const DETAILS = {
  slack: (d) => section(t("workspaces"), h("ul", { class: "rows" }, list(d.workspaces).map((w) =>
    h("li", { key: w.name }, h("div", {}, h("b", {}, w.name), lamp(w.connected ? "on" : "fault"), h("small", {}, t(`intake.${w.intake}`))))))),

  discord: (d) => [section(t("bot"), bot(d)), list(d.guilds).map((g) => section(g.name || g.id, h("ul", { class: "rows" }, list(g.channels).map((c) =>
    h("li", { key: c.id }, h("div", {}, h("b", {}, `#${c.name || c.id}`), lamp(c.listening ? "on" : "off", t(c.listening ? "listening" : "unlisted")), project(c.project)))))))],

  telegram: (d) => [d.receiver_issue && h("p", { class: "bad issue" }, d.receiver_issue), section(t("bot"), bot(d)),
    section(t("chats"), list(d.chats).length > 0 && h("ul", { class: "rows" }, d.chats.map((c) => h("li", { key: c.id }, h("div", {},
      h("b", {}, c.title || c.id), lamp(c.listen === "unlisted" ? "off" : "on", t(c.listen)), h("small", {}, c.type), h("small", {}, c.space))))))],

  lark: (d, page, block) => {
    const secret = (name) => field(t(`lark.${name}`), input(name, { type: name === "app_id" ? "text" : "password", maxlength: 512, required: name.startsWith("app"), autocomplete: "new-password" }));
    return [
      section(t("lark.address"), d.request_url && code(d.request_url), lamp(d.request_verified ? "on" : "off", t(d.request_verified ? "lark.verified" : "lark.unverified"), { words: true }),
        facts([[t("bot"), d.bot_name], [t("lark.domain"), d.domain], [t("owners"), names(d.owner_ids)], [t("chats"), typeof d.seen_chats === "number" ? d.seen_chats : names(d.seen_chats)]])),
      section(t("lark.credentials"), d.credentials_saved && lamp("on", t("lark.saved"), { words: true }),
        form(h("div", { class: "pair" }, ["app_id", "app_secret", "verification_token", "encrypt_key"].map(secret)), t("save"), (values) => {
          // The secrets leave the page before anything can go wrong with the request.
          document.querySelector("input[name=app_secret]").form.reset();
          return save(post(query("/api/connections/lark/credentials", { block }), values), t("saved"), "/api/connections/lark");
        })),
    ];
  },

  matrix: (d) => facts([[t("matrix.server"), d.homeserver], [t("bot"), d.bot_user_id]]),

  wechat: (d) => {
    const { state, generation, has_qr: ready, can_start: can } = d.login ?? {};
    const reload = "/api/connections/wechat";
    return [facts([[t("owners"), d.owner_id]]), section(t("signin"),
      lamp({ confirmed: "on", idle: "off", waiting: "off", scanned: "off", pin_required: "off" }[state] ?? "fault", t(`wechat.${state}`), { words: true }),
      ready && h("img", { class: "qr", key: `qr${generation}`, src: `/api/connections/wechat/qr?generation=${generation}`, alt: t("wechat.qr"), width: 240, height: 240 }),
      state === "pin_required" && form(field(t("wechat.pin"), input("pin", { inputmode: "numeric", pattern: "[0-9]{1,12}", "data-rule": t("field.digits"), required: true, autocomplete: "one-time-code" })), t("send"),
        ({ pin }) => save(post("/api/connections/wechat/login/pin", { pin, generation }), null, reload)),
      h("div", { class: "actions" }, button(t("wechat.start"), () => save(post("/api/connections/wechat/login", {}), null, reload), { kind: state === "pin_required" ? "" : "main", disabled: !can })))];
  },

  imessage: (d) => [
    facts([[t("companion"), d.companion_name], [t("imessage.last"), time(d.last_message_at)]]),
    section(t("imessage.handles"), form(field(t("imessage.handles"), h("textarea", { name: "handles", rows: 3, value: list(d.handles).join("\n"), spellcheck: "false" })), t("save"),
      ({ handles }) => save(patch("/api/connections/imessage/handles", { handles: handles.split(/[\n,]+/).map((x) => x.trim()).filter(Boolean) }), t("saved"), "/api/connections/imessage"))),
  ],

  github: (d) => facts([[t("github.credential"), d.credential && t(`github.${d.credential}`)], [t("github.repositories"), d.repositories],
    [t("github.dropped"), d.dropped], [t("github.refused"), d.refused]]),

  webhook: (d, page) => {
    const rows = list(d.webhooks);
    if (!rows.length) return platformPrompt(page, "webhook");
    return table([t("name"), t("webhook.where"), t("webhook.check"), t("webhook.events"), t("webhook.last")], rows.map((w) => ({
      key: `${w.direction}${w.id}`,
      cells: [
        [lamp(w.secret === "waiting" ? "off" : "on", t(`webhook.${w.secret}`)), h("b", {}, w.name || w.id), h("small", {}, t(`webhook.${w.direction}`), w.to && [arrow(), w.to])],
        w.url ? code(w.url) : w.address, w.verify, [w.events, w.refused > 0 && h("small", { class: "bad" }, ` ${t("webhook.refused", { count: w.refused })}`)], time(w.last_event_at),
      ],
    })));
  },
};

export default (page) => {
  const [platform] = page.args;
  if (!PLATFORMS.includes(platform)) return () => notFound();
  page.title = platformName(platform);
  const live = page.read(`/api/connections/${platform}`, { shape: shape(CONNECTION), every: EVERY[platform] ?? 0, background: platform === "wechat" });
  const here = () => live.data?.block;
  const modes = modeTable(page, (row) => row.block === here());
  const answers = answerers(page, (block) => block === here());
  let look = null;
  return () => [
    heading([avatar(platform), page.title], live.data && lamp(connectionLamp(live.data.state), t(`connection.${live.data.state}`), { words: true })),
    loaded(live, ({ state, block, details }) => {
      const fresh = state === "not_configured";
      if (fresh && !block) return platformPrompt(page, platform);
      if (WITH_IDENTITY.includes(platform) && !fresh) look ??= identity(page, block);
      return [
        fresh && !SELF_SERVICE.includes(platform) && platformPrompt(page, platform),
        details && DETAILS[platform](details, page, block),
        fresh && SELF_SERVICE.includes(platform) && section(t("setup.agent"), platformPrompt(page, platform)),
        look?.(),
        CHATS.includes(platform) && section(t("answers"), answers()),
        [...CHATS, "github"].includes(platform) && section(t("modes"), modes()),
      ];
    }),
  ];
};
