// Checks of server answers. A check returns the path of the first wrong field, or null.

const kind = (name) => (value, at) => (typeof value === name ? null : at);

export const str = kind("string");
export const num = kind("number");
export const bool = kind("boolean");
export const any = () => null;

/** The value may be null or missing. */
export const maybe = (check) => (value, at) => (value === null || value === undefined ? null : check(value, at));

const first = (entries, check) => {
  for (const [at, value] of entries) {
    const wrong = check(value, at);
    if (wrong) return wrong;
  }
  return null;
};

export const list = (check = any) => (value, at) =>
  Array.isArray(value) ? first(value.map((v, i) => [`${at}[${i}]`, v]), check) : at;

const plain = (value) => typeof value === "object" && value !== null && !Array.isArray(value);

export const dict = (check = any) => (value, at) =>
  plain(value) ? first(Object.entries(value).map(([k, v]) => [`${at}.${k}`, v]), check) : at;

/** An object with at least these fields. */
export const shape = (fields) => (value, at) => {
  if (!plain(value)) return at;
  for (const [name, check] of Object.entries(fields)) {
    const wrong = check(value[name], `${at}.${name}`);
    if (wrong) return wrong;
  }
  return null;
};
