// Renders markdown fixtures through the UI's mdDoc() against a minimal DOM stub and checks the
// serialized tree. Usage: node md_doc.mjs <path to app.js>
import fs from 'node:fs';
import vm from 'node:vm';
import assert from 'node:assert/strict';

class Node_ { }
class El extends Node_ {
  constructor(tag) { super(); this.tag = tag; this.attrs = {}; this.kids = []; this.style = { setProperty() {} }; }
  setAttribute(k, v) { this.attrs[k] = v; }
  addEventListener() {}
  append(...k) { this.kids.push(...k); }
}
class Txt extends Node_ { constructor(t) { super(); this.t = t; } }
const esc = s => s.replace(/&/g, '&amp;').replace(/</g, '&lt;');
const ser = n => n instanceof Txt ? esc(n.t) : n.tag === 'br' ? '<br>' : `<${n.tag}${n.attrs.href ? ` href=${n.attrs.href}` : ''}>${n.kids.map(ser).join('')}</${n.tag}>`;
const document = { createElement: t => new El(t), createTextNode: t => new Txt(t), querySelector: () => ({ content: 't' }), getElementById: () => ({}) };
const src = fs.readFileSync(process.argv[2], 'utf8');
// Take only the pure helpers (h .. md/mdDoc/listTree), not the app bootstrap.
const start = src.indexOf('function h(');
const end = src.indexOf('// ---- api ----');
const ctx = { document, Node: Node_, console };
vm.createContext(ctx);
vm.runInContext("const SVG='';" + src.slice(start, end) + ';this.mdDoc=mdDoc;this.inline=inline;', ctx);
const r = t => ctx.mdDoc(t).map(ser).join('');

assert.equal(r('# Title\n\nHello **bold** and `code` and *em*.'),
  '<h2>Title</h2><p>Hello <b>bold</b> and <code>code</code> and <i>em</i>.</p>');
assert.equal(r('- a\n- b\n  - c\n  - d\n- e'), '<ul><li>a</li><li>b<ul><li>c</li><li>d</li></ul></li><li>e</li></ul>');
assert.equal(r('1. one\n2. two'), '<ol><li>one</li><li>two</li></ol>');
assert.equal(r('```rust\nlet a = 1 < 2;\n\nx\n```\nafter'), '<pre><code>let a = 1 &lt; 2;\n\nx</code></pre><p>after</p>');
assert.equal(r('> quote\n> more\n\n---\n\n[site](https://x.io/a) and https://y.io'),
  '<blockquote><p>quote<br>more</p></blockquote><hr></hr><p><a href=https://x.io/a>site</a> and <a href=https://y.io>https://y.io</a></p>');
// continuation line of a list item stays in the item
assert.equal(r('- one\n  wraps\n- two'), '<ul><li>one wraps</li><li>two</li></ul>');
// HTML and unsafe links stay inert text
assert.equal(r('<img src=x onerror=alert(1)>'), '<p>&lt;img src=x onerror=alert(1)></p>');
assert.equal(r('[x](javascript:alert(1))'), '<p>[x](javascript:alert(1))</p>');
// unterminated fence and empty input do not hang or throw
assert.equal(r('```\nopen'), '<pre><code>open</code></pre>');
assert.equal(r(''), '');
// snake_case and 2*3*4 are not emphasis
assert.equal(r('a_b_c and 2*3*4'), '<p>a_b_c and 2*3*4</p>');
console.log('md ok');
