// Applies the colour scheme before the first paint. Also loaded by the sign-in page.
(() => {
  const KEY = "crabwire-theme";
  const valid = (value) => (["light", "dark", "system"].includes(value) ? value : null);
  const stored = (key) => {
    try {
      return valid(localStorage.getItem(key));
    } catch {
      return null;
    }
  };
  const cookie = (name) =>
    valid(document.cookie.split("; ").find((pair) => pair.startsWith(`${name}=`))?.slice(name.length + 1));
  const apply = (value) => {
    document.documentElement.style.colorScheme = value === "system" ? "light dark" : value;
  };
  let current =
    stored(KEY) ?? cookie("crabwireAppearance") ?? cookie("siteAppearance") ?? stored("theme") ?? "system";
  apply(current);
  addEventListener("storage", (event) => {
    if (event.key !== KEY && event.key !== null) return;
    current = valid(event.newValue) ?? "system";
    apply(current);
    dispatchEvent(new Event("crabwire-theme"));
  });
  window.crabwireTheme = {
    get: () => current,
    set(value) {
      current = valid(value) ?? "system";
      apply(current);
      try {
        localStorage.setItem(KEY, current);
      } catch {
        // Without storage the choice lasts until the page is left.
      }
    },
  };
})();
