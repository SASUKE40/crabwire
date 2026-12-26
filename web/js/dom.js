// Elements from plain functions. Views return fresh nodes and `patch` moves the differences into the page, so that
// focus, typed text and scroll positions survive an update. Data only ever becomes text nodes or attributes.

const SVG = new Set(["svg", "path", "circle", "g"]);

/** Creates an element. `on*` members are listeners; `key` names a node among its siblings; `after` runs with the live
 *  element each time it was put in the page or updated. */
export function h(tag, props, ...children) {
  const el = SVG.has(tag) ? document.createElementNS("http://www.w3.org/2000/svg", tag) : document.createElement(tag);
  el.append(...nodes(children));
  for (const [name, value] of Object.entries(props ?? {})) {
    if (name.startsWith("on")) {
      if (value) listen(el, name.slice(2), value);
    } else if (name === "key" || name === "after") el[`$${name}`] = value;
    else if (name === "value" && tag !== "option") el.value = el.$value = value ?? "";
    else if (name === "checked") el.checked = el.$checked = Boolean(value);
    else if (value !== null && value !== undefined && value !== false) {
      // `tips.js` shows it; the browser has its own look for a `title`.
      el.setAttribute(name === "title" ? "data-tip" : name, value === true ? "" : value);
    }
  }
  return el;
}

/** Flattens children; empty values vanish and other values become text. */
export function nodes(children) {
  return [children]
    .flat(Infinity)
    .filter((child) => child !== null && child !== undefined && child !== false && child !== "")
    .map((child) => (child instanceof Node ? child : document.createTextNode(String(child))));
}

function dispatch(event) {
  return this.$on[event.type]?.call(this, event);
}

function listen(el, type, handler) {
  el.$on ??= {};
  if (!(type in el.$on)) el.addEventListener(type, dispatch);
  el.$on[type] = handler;
}

const alike = (a, b) => a.nodeName === b.nodeName && a.$key === b.$key;

/** Makes the children of `host` look like `children`. */
export function patch(host, children) {
  const wanted = nodes(children);
  const keyed = new Map([...host.childNodes].filter((n) => n.$key !== undefined).map((n) => [n.$key, n]));
  let at = host.firstChild;
  for (const node of wanted) {
    const old = node.$key === undefined ? at : keyed.get(node.$key);
    if (!old || !alike(old, node)) {
      host.insertBefore(node, at);
      settled(node);
      continue;
    }
    // A second node with the same key is a new element.
    keyed.delete(node.$key);
    if (old === at) at = at.nextSibling;
    else host.insertBefore(old, at);
    sync(old, node);
  }
  while (at) {
    const next = at.nextSibling;
    at.remove();
    at = next;
  }
}

function settled(node) {
  if (node.nodeType !== Node.ELEMENT_NODE) return;
  for (const child of node.children) settled(child);
  node.$after?.(node);
}

function sync(old, node) {
  // An element that a script places by itself keeps what it has.
  if (old.$own) return;
  if (old.nodeType !== Node.ELEMENT_NODE) {
    if (old.data !== node.data) old.data = node.data;
    return;
  }
  for (const { name, value } of node.attributes) {
    if (old.getAttribute(name) !== value) old.setAttribute(name, value);
  }
  for (const { name } of [...old.attributes]) {
    const theirs = name === "open" || (name === "aria-busy" && old.$busy);
    if (!node.hasAttribute(name) && !theirs) old.removeAttribute(name);
  }
  for (const type of Object.keys(old.$on ?? {})) if (!node.$on?.[type]) old.$on[type] = null;
  for (const [type, handler] of Object.entries(node.$on ?? {})) listen(old, type, handler);
  const typed = ["value", "checked"].filter((name) => node[`$${name}`] !== old[`$${name}`]);
  patch(old, [...node.childNodes]);
  for (const name of typed) {
    old[`$${name}`] = node[`$${name}`];
    if (old[name] !== node[name]) old[name] = node[name];
  }
  // A select with a value is always controlled: its options may have changed under it.
  if (old.nodeName === "SELECT" && node.$value !== undefined && old.value !== node.value) old.value = node.value;
  old.$after = node.$after;
  old.$after?.(old);
}
