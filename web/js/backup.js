// The notes as a zip archive.

import { changed, get, send } from "./api.js";
import { h } from "./dom.js";
import { t } from "./i18n.js";
import { button, section, toast } from "./ui.js";

const counts = (done) => ["created", "updated", "unchanged", "conflict", "skipped"]
  .filter((name) => done[name] > 0 || name === "created").map((name) => `${t(`import.${name}`)} ${done[name] ?? 0}`).join(" · ");

async function download() {
  const blob = await get("/api/memory/export", { as: "blob" });
  const day = new Date().toISOString().slice(0, 10).replaceAll("-", "");
  const href = URL.createObjectURL(blob);
  h("a", { href, download: `crabwire-memory-${day}.zip` }).click();
  setTimeout(() => URL.revokeObjectURL(href), 60_000);
}

export function backup(page) {
  let file = null;

  const load = async (event) => {
    const [chosen] = event.currentTarget.files;
    event.currentTarget.value = "";
    if (!chosen) return;
    const done = await send("POST", "/api/memory/import", { body: chosen, type: "application/zip" });
    toast(counts(done), { wait: 12_000 });
    await changed("/api/memory", "/api/board");
  };

  return () => section(t("backup.archive"), h("div", { class: "actions" }, button(t("backup.download"), download),
    button(t("backup.upload"), () => file.click()),
    h("input", { type: "file", accept: ".zip,application/zip", hidden: true, after: (el) => { file = el; },
      onchange: (event) => load(event).catch((error) => toast(error.code && / /.test(error.code) ? error.code : t("import.failed"), { bad: true })) })));
}
