// Run with: node --test tests/markdown.mjs
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

// Just enough of a page to see what was built.
class Node {
  static ELEMENT_NODE = 1;
}
class Text extends Node {
  constructor(data) { super(); this.data = data; }
  get html() { return this.data.replace(/&/g, "&amp;").replace(/</g, "&lt;"); }
}
class Element extends Node {
  constructor(tag) { super(); Object.assign(this, { tag, attributes: {}, children: [] }); }
  append(...children) { this.children.push(...children); }
  setAttribute(name, value) { this.attributes[name] = value; }
  get html() {
    const attributes = Object.entries(this.attributes).map(([name, value]) => ` ${name}="${value}"`).join("");
    return `<${this.tag}${attributes}${this.checked ? " checked" : ""}>${this.children.map((child) => child.html).join("")}</${this.tag}>`;
  }
}
Object.assign(globalThis, { Node, document: { createElement: (tag) => new Element(tag), createTextNode: (data) => new Text(data) } });

const source = (name) => readFileSync(new URL(`../web/js/${name}`, import.meta.url), "utf8");
const module = (code) => `data:text/javascript,${encodeURIComponent(code)}`;
const { markdown } = await import(module(source("markdown.js").replace("./dom.js", module(source("dom.js")))));

const LINK = ' target="_blank" rel="noopener noreferrer"';
const html = (text) => markdown(text).map((node) => node.html).join("");
const same = (cases) => { for (const [text, wanted] of cases) assert.equal(html(text), wanted, text); };

test("marks within a line", () => same([
  ["**bold** and *italic*, __bold__ and _italic_, ~~gone~~", "<p><strong>bold</strong> and <em>italic</em>, <strong>bold</strong> and <em>italic</em>, <del>gone</del></p>"],
  ["***both*** and **a *b* c**", "<p><strong><em>both</em></strong> and <strong>a <em>b</em> c</strong></p>"],
  ["`a **b** <i>` and ``a ` b``", "<p><code>a **b** &lt;i></code> and <code>a ` b</code></p>"],
  ["\\*not\\* italic", "<p>*not* italic</p>"],
  ["snake_case_name, 2 * 3 * 4, 2*3*4, **open, a ~ b, `open", "<p>snake_case_name, 2 * 3 * 4, 2*3*4, **open, a ~ b, `open</p>"],
  ["**Friday**, 7:30.", "<p><strong>Friday</strong>, 7:30.</p>"],
]));

test("blocks", () => same([
  ["# One\n## Two ##\n#none", "<h3>One</h3><h4>Two</h4><p>#none</p>"],
  ["one\n  two\n\nthree", "<p>one\n  two</p><p>three</p>"],
  ["Done:\n- a\n- b\n  more\n    - c\n\nEnd", "<p>Done:</p><ul><li><p>a</p></li><li><p>b\nmore</p><ul><li><p>c</p></li></ul></li></ul><p>End</p>"],
  ["3. a\n4. b", '<ol start="3"><li><p>a</p></li><li><p>b</p></li></ol>'],
  ["It was in\n1986. What a year", "<p>It was in\n1986. What a year</p>"],
  ["- [x] a\n- [ ] b", '<ul><li class="task"><input type="checkbox" disabled="" checked></input><div><p>a</p></div></li><li class="task"><input type="checkbox" disabled=""></input><div><p>b</p></div></li></ul>'],
  ["> a\n> > b", "<blockquote><p>a</p><blockquote><p>b</p></blockquote></blockquote>"],
  ["```js\nif (a) {\n  **b**\n}\n```\nend", '<pre tabindex="0"><code>if (a) {\n  **b**\n}</code></pre><p>end</p>'],
  ["```\nnever closed", '<pre tabindex="0"><code>never closed</code></pre>'],
  ["a\n\n---\n\nb", "<p>a</p><hr></hr><p>b</p>"],
  ["| a | b |\n|---|:-:|\n| 1 | x \\| y |\n| 2 |", '<div class="scroll" tabindex="0"><table><thead><tr><th scope="col">a</th><th scope="col">b</th></tr></thead><tbody><tr><td>1</td><td>x | y</td></tr><tr><td>2</td><td></td></tr></tbody></table></div>'],
]));

test("links say where they go", () => same([
  ["See https://a.example/x_y_z.", `<p>See <a href="https://a.example/x_y_z"${LINK}>https://a.example/x_y_z</a>.</p>`],
  ["**https://a.example**", `<p><strong><a href="https://a.example"${LINK}>https://a.example</a></strong></p>`],
  ["[your bank](https://evil.example/a_(b))", `<p><a href="https://evil.example/a_(b)"${LINK}>your bank</a><small> (evil.example)</small></p>`],
  ["https://bank.example@evil.example/", `<p><a href="https://bank.example@evil.example/"${LINK}>https://bank.example@evil.example/</a><small> (evil.example)</small></p>`],
  ["![pixel](https://evil.example/p.png)", `<p><a href="https://evil.example/p.png"${LINK}>pixel</a><small> (evil.example)</small></p>`],
]));

test("text of strangers stays text", () => same([
  ["<img src=x onerror=alert(1)><script>alert(1)</script>", "<p>&lt;img src=x onerror=alert(1)>&lt;script>alert(1)&lt;/script></p>"],
  ["[x](javascript:alert(1)) [y](data:text/html,z) [z](/logout)", "<p>[x](javascript:alert(1)) [y](data:text/html,z) [z](/logout)</p>"],
]));

test("no text takes long", () => {
  const parts = ["*", "**a ", "_a", "~~", "`", "` `` ", "[", "[a](http://", "![", "> ", "- ", "  - a\n", "|", "|-\n", "# ", "#", " ", "\n", "1. ", "\\", "http://", "---\n", "```\n", "*a_", "a|b\n-|-\n", ">- "];
  for (const part of parts) {
    const text = part.repeat(Math.ceil(100_000 / part.length));
    for (const long of [text, `${text}x`, `x ${text}`]) {
      const from = performance.now();
      markdown(long);
      const took = performance.now() - from;
      assert.ok(took < 1500, `${JSON.stringify(part)} took ${Math.round(took)} ms`);
    }
  }
});
