'use strict';
// All dynamic text reaches the DOM through text nodes (h() / textContent): never as HTML.
const TOKEN = document.querySelector('meta[name=token]').content;
const $side = document.getElementById('sidebar');
const $view = document.getElementById('view');
const SVG = 'http://www.w3.org/2000/svg';

function h(tag, attrs, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (k === 'style') { // CSP forbids inline style attributes; the CSSOM is allowed
      for (const decl of String(v).split(';')) { const i = decl.indexOf(':'); if (i > 0) e.style.setProperty(decl.slice(0, i).trim(), decl.slice(i + 1).trim()); }
    }
    else if (v === true) e.setAttribute(k, '');
    else if (v !== false && v != null) e.setAttribute(k, String(v));
  }
  for (const k of kids.flat(Infinity)) if (k != null && k !== false) e.append(k instanceof Node ? k : document.createTextNode(String(k)));
  return e;
}
// replaceChildren that skips null/false and flattens arrays (never stringifies them)
function fill(el, ...kids) {
  el.replaceChildren(...kids.flat(Infinity).filter(k => k != null && k !== false).map(k => (k instanceof Node ? k : document.createTextNode(String(k)))));
}
function svg(tag, attrs) {
  const e = document.createElementNS(SVG, tag);
  for (const [k, v] of Object.entries(attrs || {})) e.setAttribute(k, String(v));
  return e;
}
const go = hash => { location.hash = hash; };
const goTo = hash => () => go(hash);
const cls = s => String(s).replace(/[^a-z-]/g, '');

// ---- formatting ---------------------------------------------------------------------------
function fmtDur(s) {
  s = Math.max(0, Math.round(s));
  if (s < 60) return s + 's';
  if (s < 3600) return Math.floor(s / 60) + 'm' + (s % 60 ? ' ' + (s % 60) + 's' : '');
  if (s < 86400) return Math.floor(s / 3600) + 'h ' + Math.floor(s % 3600 / 60) + 'm';
  return Math.floor(s / 86400) + 'd ' + Math.floor(s % 86400 / 3600) + 'h';
}
const ago = (t, now) => (t > now ? 'in ' + fmtDur(t - now) : fmtDur(now - t) + ' ago');
const usd = v => '$' + Number(v).toFixed(2);
const clock = t => new Date(t * 1000).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' });
const dayLabel = t => {
  const d = new Date(t * 1000), n = new Date();
  const diff = Math.round((new Date(n.getFullYear(), n.getMonth(), n.getDate()) - new Date(d.getFullYear(), d.getMonth(), d.getDate())) / 864e5);
  return diff === 0 ? 'Today' : diff === 1 ? 'Yesterday' : d.toLocaleDateString([], { weekday: 'long', month: 'short', day: 'numeric' });
};
const PALETTE = ['#007aff', '#5856d6', '#af52de', '#ff2d55', '#ff9500', '#34c759', '#30b0c7', '#a2845e'];
function hue(name) { let x = 0; for (const c of name) x = (x * 31 + c.charCodeAt(0)) >>> 0; return PALETTE[x % PALETTE.length]; }
function avatar(name, size, state) {
  return h('div', { class: 'avatar', style: `width:${size}px;height:${size}px;background:${hue(name)};font-size:${Math.round(size * .45)}px` },
    name.slice(0, 1).toUpperCase(), state ? h('span', { class: 'dot ' + cls(state) }) : null);
}
const pill = (s, text) => h('span', { class: 'pill ' + cls(s) }, text || s);

// ---- markdown-lite -> DOM (no HTML) ---------------------------------------------------------
function inline(text) {
  const out = [];
  const re = /`([^`\n]+)`|\*\*([^*\n]+)\*\*|\[([^\]\n]+)\]\((https?:\/\/[^\s)<>]+)\)|(https?:\/\/[^\s)<>]+)|(?<![\w*])\*([^*\n]+)\*(?![\w*])/g;
  let last = 0, m;
  while ((m = re.exec(text))) {
    if (m.index > last) out.push(text.slice(last, m.index));
    if (m[1] != null) out.push(h('code', {}, m[1]));
    else if (m[2] != null) out.push(h('b', {}, m[2]));
    else if (m[4] != null) out.push(h('a', { href: m[4], target: '_blank', rel: 'noopener noreferrer' }, m[3]));
    else if (m[5] != null) out.push(h('a', { href: m[5], target: '_blank', rel: 'noopener noreferrer' }, m[5]));
    else out.push(h('i', {}, m[6]));
    last = re.lastIndex;
  }
  if (last < text.length) out.push(text.slice(last));
  return out;
}
function md(text) {
  const out = [];
  text.split(/```[^\n]*\n?/).forEach((part, i) => {
    if (i % 2 === 1) { out.push(h('pre', {}, h('code', {}, part.replace(/\n$/, '')))); return; }
    for (const para of part.split(/\n{2,}/)) {
      const lines = para.split('\n').filter(l => l.trim());
      if (!lines.length) continue;
      if (lines.every(l => /^\s*[-*] /.test(l))) out.push(h('ul', {}, lines.map(l => h('li', {}, inline(l.replace(/^\s*[-*] /, ''))))));
      else out.push(h('p', {}, lines.flatMap((l, j) => [j ? h('br') : null, inline(l)])));
    }
  });
  return out;
}

// Block-level markdown for whole documents (persona, memory, orders). Headings, lists, quotes,
// rules, fenced code and paragraphs; everything is built from text nodes, never HTML.
function mdDoc(text) {
  const out = [];
  const lines = text.replace(/\r\n?/g, '\n').split('\n');
  let i = 0, para = [];
  const flush = () => { if (para.length) out.push(h('p', {}, para.flatMap((l, j) => [j ? h('br') : null, inline(l)]))); para = []; };
  const item = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/;
  while (i < lines.length) {
    const l = lines[i];
    let m;
    if ((m = /^\s*(```|~~~)/.exec(l))) {
      flush();
      const body = [];
      for (i++; i < lines.length && !lines[i].trimStart().startsWith(m[1]); i++) body.push(lines[i]);
      i++;
      out.push(h('pre', {}, h('code', {}, body.join('\n'))));
    } else if ((m = /^(#{1,6})\s+(.*?)\s*#*\s*$/.exec(l))) {
      flush(); out.push(h('h' + Math.min(6, m[1].length + 1), {}, inline(m[2]))); i++;
    } else if (/^\s*([-*_])(\s*\1){2,}\s*$/.test(l)) {
      flush(); out.push(h('hr')); i++;
    } else if (/^\s*>/.test(l)) {
      flush();
      const q = [];
      for (; i < lines.length && /^\s*>/.test(lines[i]); i++) q.push(lines[i].replace(/^\s*> ?/, ''));
      out.push(h('blockquote', {}, mdDoc(q.join('\n'))));
    } else if (item.test(l)) {
      flush();
      const first = item.exec(l);
      const base = first[1].length, ordered = /\d/.test(first[2]);
      const items = [];
      for (; i < lines.length; i++) {
        const im = item.exec(lines[i]);
        if (im && im[1].length >= base) items.push({ depth: im[1].length - base, ordered: /\d/.test(im[2]), text: im[3] });
        else if (!im && items.length && /^\s+\S/.test(lines[i])) items[items.length - 1].text += ' ' + lines[i].trim();
        else break;
      }
      out.push(listTree(items, ordered));
    } else if (!l.trim()) { flush(); i++; }
    else { para.push(l); i++; }
  }
  flush();
  return out;
}
// Nest flat list items by indentation: deeper items become a child list of the previous item.
function listTree(items, ordered) {
  const list = h(ordered ? 'ol' : 'ul', {});
  let k = 0;
  while (k < items.length) {
    const li = h('li', {}, inline(items[k].text));
    const sub = [];
    for (k++; k < items.length && items[k].depth > items[0].depth; k++) sub.push(items[k]);
    if (sub.length) { const min = Math.min(...sub.map(x => x.depth)); li.append(listTree(sub.map(x => ({ ...x, depth: x.depth - min })), sub[0].ordered)); }
    list.append(li);
  }
  return list;
}

// ---- api ----------------------------------------------------------------------------------
function showErr(msg) {
  const e = document.getElementById('err');
  e.hidden = !msg; e.textContent = msg || '';
}
async function api(path, body) {
  const opt = body === undefined ? {} : {
    method: 'POST', body: JSON.stringify(body),
    headers: { 'Content-Type': 'application/json', 'X-Droid-Token': TOKEN },
  };
  const r = await fetch(path, opt);
  let j = null;
  try { j = await r.json(); } catch (_) { /* non-JSON error */ }
  if (!r.ok) throw new Error((j && j.error) || r.status + ' ' + r.statusText);
  return j;
}
async function act(path, body, then) {
  try { showErr(''); const r = await api(path, body); if (then) then(r); tick(true); return r; }
  catch (e) { showErr(e.message); return null; }
}
const reply = (id, text) => act('/api/msg', { id, text, no_wake: false });

// ---- shared widgets -----------------------------------------------------------------------
function sparkline(vals, color) {
  const W = 240, H = 34, n = vals.length, bw = W / n, mx = Math.max(900, ...vals);
  const s = svg('svg', { class: 'spark', viewBox: `0 0 ${W} ${H}`, preserveAspectRatio: 'none', role: 'img', 'aria-label': 'activity, last 24 hours' });
  vals.forEach((v, i) => {
    const bh = Math.max(2, (v / mx) * (H - 2));
    s.append(svg('rect', { x: i * bw + 1, y: H - bh, width: bw - 2, height: bh, rx: 2, fill: v > 0 ? color : 'currentColor', opacity: v > 0 ? 0.9 : 0.12 }));
  });
  return s;
}
function stateText(d) {
  if (d.state === 'config-error') return 'Config error';
  if (d.blocked) return 'Needs your reply';
  if (d.state === 'working') return d.current ? d.current.title : 'Working';
  if (d.state === 'paused') return 'Paused';
  return 'Idle' + (d.pending ? ' · ' + d.pending + ' queued' : '');
}
const dispState = d => (d.blocked ? 'blocked' : d.state);

function hasDraft(root) {
  return [...root.querySelectorAll('input,textarea')].some(e => e === document.activeElement || (e.type !== 'checkbox' && e.value));
}

const COORD = 'coordinator';
// The give form. `asGoal` fixes it to goals: no droid to pick, since the coordinator plans.
function giveForm(droids, fixed, asGoal) {
  const workers = droids.filter(d => d !== COORD);
  const sel = fixed || asGoal ? null : h('select', { 'aria-label': 'droid' }, workers.map(d => h('option', { value: d }, d)));
  const title = h('input', { type: 'text', placeholder: asGoal ? 'What should the crew achieve?' : 'What should it do?', 'aria-label': 'title' });
  const body = h('textarea', { rows: 3, placeholder: 'Details (optional)', 'aria-label': 'details' });
  const goal = h('input', { type: 'checkbox', checked: !!asGoal, onchange: () => { if (sel) sel.hidden = goal.checked; hint.hidden = !goal.checked; } });
  const hint = h('div', { class: 'dim', hidden: !asGoal }, 'The coordinator writes the roadmap and hands each item to a droid, one at a time.');
  const budget = h('input', { type: 'number', step: '0.5', min: '0', placeholder: 'Budget $', 'aria-label': 'budget' });
  const after = h('input', { type: 'text', placeholder: 'Start after, e.g. 30m', 'aria-label': 'start after' });
  return h('form', { class: 'give', onsubmit: ev => {
    ev.preventDefault();
    if (!title.value.trim()) return;
    const g = goal.checked, droid = g ? COORD : fixed || sel.value;
    act('/api/give', { droid, title: title.value, body: body.value, goal: g,
      budget: budget.value === '' ? null : Number(budget.value), after: after.value },
    r => { title.value = ''; body.value = ''; go(g ? '#/task/' + r.id : '#/droid/' + encodeURIComponent(droid)); });
  } }, sel, title, body, hint, h('div', { class: 'row' },
    asGoal ? null : h('label', { class: 'row', title: 'The coordinator plans it and assigns each item to a droid' }, goal, 'Goal for the crew'), budget, after,
    h('span', { style: 'flex:1' }), h('button', { class: 'btn primary' }, asGoal ? 'Give goal' : 'Give')));
}

// ---- sidebar --------------------------------------------------------------------------------
let OV = null;
function renderSidebar() {
  const o = OV, route = location.hash.slice(1) || '/';
  const blocked = o.droids.reduce((n, d) => n + d.blocked, 0);
  document.title = (blocked ? '(' + blocked + ') ' : '') + 'Droids';
  const item = (href, icon, color, title, sub, badge) => h('a', { class: 'nav' + (route === href.slice(1) || (href.length > 3 && route.startsWith(href.slice(1) + '/') ) ? ' on' : ''), href },
    icon, h('div', { class: 'meta' }, h('div', { class: 't' }, title), sub ? h('div', { class: 's' }, sub) : null), badge ? h('span', { class: 'badge' }, badge) : null);
  const ic = (g, c) => h('div', { class: 'icon', style: 'background:' + c }, g);
  fill($side,
    h('div', { class: 'brand' }, h('div', { class: 'logo' }, '◆'), 'Droids'),
    item('#/', ic('▦', '#007aff'), 0, 'Fleet', null, blocked || null),
    item('#/goals', ic('◎', '#af52de'), 0, 'Goals', o.goals_active ? o.goals_active + ' in progress' : null, null),
    item('#/tasks', ic('☰', '#8e8e93'), 0, 'Tasks', null, null),
    h('div', { class: 'sec' }, 'Crew'),
    o.droids.length ? o.droids.map(d => {
      const s = dispState(d);
      return h('a', { class: 'nav' + (route === '/droid/' + encodeURIComponent(d.name) ? ' on' : ''), href: '#/droid/' + encodeURIComponent(d.name) },
        avatar(d.name, 30, s),
        h('div', { class: 'meta' }, h('div', { class: 't' }, d.name), h('div', { class: 's', style: d.blocked ? 'color:var(--red)' : '' }, stateText(d))),
        d.blocked ? h('span', { class: 'badge' }, d.blocked) : null);
    }) : h('div', { class: 'nav dim' }, 'No droids yet. Run: droid new <name>'),
    h('div', { class: 'daemon' }, h('i', { class: o.daemon.running ? '' : 'off' }),
      o.daemon.running ? 'Scheduler running' : 'Scheduler stopped'));
}

// ---- fleet ----------------------------------------------------------------------------------
const fleet = {
  async refresh(first) {
    const o = OV;
    if (!first && hasDraft($view)) return;
    const working = o.droids.filter(d => d.state === 'working').length;
    const blocked = o.droids.reduce((n, d) => n + d.blocked, 0);
    const queued = o.droids.reduce((n, d) => n + d.pending, 0);
    const stat = (n, label, hot) => h('div', { class: 'stat' + (hot ? ' hot' : '') }, h('b', {}, n), h('span', {}, label));
    const needs = o.needs_you.map(t => {
      const input = h('input', { type: 'text', placeholder: 'Reply to ' + t.droid + '…', 'aria-label': 'reply' });
      return h('div', { class: 'needs' },
        h('div', { class: 'h' }, avatar(t.droid, 22), h('a', { href: '#/droid/' + encodeURIComponent(t.droid) }, t.droid), pill(t.status), h('span', {}, '#' + t.id + ' ' + t.title)),
        t.result ? h('pre', {}, t.result) : null,
        t.status === 'blocked' ? h('form', { class: 'reply', onsubmit: ev => { ev.preventDefault(); if (input.value.trim()) reply(t.id, input.value).then(() => { input.value = ''; }); } },
          input, h('button', { class: 'btn primary' }, 'Reply')) : null);
    });
    const card = d => h('div', { class: 'card', tabindex: 0, role: 'link', onclick: goTo('#/droid/' + encodeURIComponent(d.name)),
      onkeydown: e => { if (e.key === 'Enter') go('#/droid/' + encodeURIComponent(d.name)); } },
      h('div', { class: 'row' }, avatar(d.name, 36, dispState(d)), h('div', { style: 'flex:1;min-width:0' }, h('b', {}, d.name)), pill(dispState(d), d.blocked ? 'needs you' : d.state)),
      h('div', { class: 'cur' }, stateText(d)),
      sparkline(d.activity || [], hue(d.name)),
      h('div', { class: 'foot' }, h('span', {}, d.heartbeat ? '♥ ' + (d.heartbeat.in_active_hours ? 'next ' + ago(d.heartbeat.next_at, o.now) : 'off-hours') : 'no heartbeat'),
        h('span', {}, usd(d.spend_24h || 0) + ' · 24h')));
    fill($view, h('div', { class: 'page' },
      h('h1', {}, 'Fleet'),
      h('p', { class: 'sub' }, o.droids.length + (o.droids.length === 1 ? ' droid' : ' droids') + ' · ' + (o.daemon.running ? 'scheduler running (pid ' + o.daemon.pid + ')' : 'scheduler stopped')),
      h('div', { class: 'stats' }, stat(working, 'working now'), stat(blocked, 'waiting on you', blocked > 0), stat(queued, 'queued'), stat(usd(o.spend_24h), 'spent, last 24h')),
      needs.length ? [h('h2', {}, 'Needs you'), needs] : null,
      h('h2', {}, 'Crew'),
      o.droids.length ? h('div', { class: 'cards' }, o.droids.map(card)) : h('div', { class: 'empty' }, 'No droids yet. Create one with ', h('code', {}, 'droid new <name>'), '.'),
      h('h2', {}, 'Finished in the last 24 hours'),
      o.recent.length ? h('div', { class: 'list' }, o.recent.map(t => h('div', { class: 'li', onclick: goTo('#/task/' + t.id) },
        avatar(t.droid, 22), h('span', { class: 'ti' }, t.title), pill(t.status), h('span', { class: 'dim' }, ago(t.updated_at, o.now)))))
        : h('div', { class: 'list' }, h('div', { class: 'empty' }, 'Nothing yet')),
      o.droids.length ? h('details', {}, h('summary', { class: 'sec', style: 'cursor:pointer' }, 'Give a task'), giveForm(o.droids.map(d => d.name))) : null));
  },
};

// ---- droid: chat + inspector ----------------------------------------------------------------
const runCache = new Map();      // run id -> {events, next, live, loaded}
const expanded = new Set();      // run ids the user opened
const openTools = new Set();     // tool group keys
const showPrompt = new Set();
let inspTab = 'overview';

async function loadRun(item) {
  let c = runCache.get(item.run_id);
  if (!c) { c = { events: [], next: null, live: true, loaded: false, state: 'ok' }; runCache.set(item.run_id, c); }
  if (c.loaded && !c.live) return;
  const live = item.status === 'running';
  for (let i = 0; i < 40; i++) {
    const r = await api('/api/run/' + item.run_id + '/events' + (c.next == null ? '' : '?after=' + c.next));
    c.state = r.state;
    if (r.state !== 'ok') break;
    if (r.skipped && c.next == null) c.events.push({ k: 'skip' });
    c.events.push(...r.events);
    const more = r.next < r.size && r.next !== c.next;
    c.next = r.next;
    if (!more) break;
  }
  c.loaded = true; c.live = live;
}

function toolGroup(run, idx, tools) {
  const names = [...new Set(tools.map(t => t.name))];
  const key = run + ':' + idx;
  const d = h('details', { class: 'tools', open: openTools.has(key), ontoggle: () => { d.open ? openTools.add(key) : openTools.delete(key); } },
    h('summary', {}, tools.length + (tools.length === 1 ? ' tool call' : ' tool calls') + ' · ' + names.slice(0, 4).join(', ') + (names.length > 4 ? '…' : '')),
    h('div', { class: 'tl' }, tools.map(t => h('div', { class: 'tool' + (t.res && t.res.error ? ' err' : '') },
      h('div', { class: 'c' }, '→ ' + t.summary), t.res && t.res.text ? h('pre', {}, t.res.text) : null))));
  return d;
}

function runBlock(item, c, live) {
  const out = [];
  const title = item.kind === 'heartbeat' ? '♥ Heartbeat' : 'Run ' + item.run_id + (item.task_title ? ' · #' + item.task_id + ' ' + item.task_title : '');
  const dur = (item.ended_at || OV.now) - item.started_at;
  out.push(h('div', { class: 'sys' }, h('span', { class: 'hr' }), title + ' · ' + clock(item.started_at) + ' · ' + fmtDur(dur) + (item.cost_usd ? ' · ' + usd(item.cost_usd) : ''),
    h('span', { class: 'hr' }), item.has_log && c && c.events.some(e => e.k === 'prompt') ? h('button', { class: 'btn sm', onclick: () => { showPrompt.has(item.run_id) ? showPrompt.delete(item.run_id) : showPrompt.add(item.run_id); render(); } }, showPrompt.has(item.run_id) ? 'Hide prompt' : 'Prompt') : null));
  if (!c || c.state !== 'ok') { out.push(h('div', { class: 'res' }, c && c.state === 'pruned' ? 'Transcript was pruned' : c && c.state === 'missing' ? 'Transcript file is gone' : 'Loading…')); return out; }
  let group = [], gi = 0, byId = new Map();
  const flush = () => { if (group.length) { out.push(toolGroup(item.run_id, gi++, group)); group = []; } };
  for (const e of c.events) {
    if (e.k === 'tool') { const t = { ...e, res: null }; byId.set(e.id, t); group.push(t); continue; }
    if (e.k === 'tool_result') { const t = byId.get(e.id); if (t) t.res = e; continue; }
    flush();
    if (e.k === 'text') out.push(h('div', { class: 'msg droid' }, h('div', { class: 'bub' }, md(e.text))));
    else if (e.k === 'prompt' && showPrompt.has(item.run_id)) out.push(h('div', { class: 'assign from' }, h('div', { class: 'k' }, 'Prompt'), h('div', { class: 'bd mono' }, e.text)));
    else if (e.k === 'skip') out.push(h('div', { class: 'res' }, '… earlier output skipped …'));
    else if (e.k === 'result') out.push(h('div', { class: 'res ' + (e.ok ? 'ok' : 'bad') }, (e.ok ? '✓ ' : '✕ ' + e.subtype + ' · ') + (e.turns ?? '?') + ' turns · ' + usd(e.cost) + ' · ' + fmtDur(e.secs)));
  }
  flush();
  if (live) out.push(h('div', { class: 'typing', 'aria-label': 'working' }, h('i'), h('i'), h('i')));
  return out;
}

function chatNodes(tl, d) {
  const items = tl.items, out = [];
  const runs = items.filter(i => i.type === 'run');
  const recent = new Set(runs.filter(r => r.kind !== 'heartbeat').slice(-3).map(r => r.run_id));
  let day = null;
  for (const it of items) {
    const dl = dayLabel(it.t);
    if (dl !== day) { day = dl; out.push(h('div', { class: 'day' }, dl)); }
    if (it.type === 'assignment') {
      const t = it.task, mine = t.created_by === 'operator';
      out.push(h('div', { class: 'assign' + (mine ? '' : ' from'), title: clock(it.t) },
        h('div', { class: 'k' }, (mine ? 'You' : t.created_by) + ' · ' + (t.kind === 'goal' ? 'goal' : 'task') + ' #' + t.id + ' · ' + clock(it.t)),
        h('div', { class: 'ti' }, t.title), t.body ? h('div', { class: 'bd' }, t.body) : null));
    } else if (it.type === 'operator') {
      out.push(h('div', { class: 'msg me', title: clock(it.t) }, h('div', { class: 'bub' }, md(it.body)), h('div', { class: 'sub-s' }, it.delivered ? 'Delivered' : 'Queued · ' + clock(it.t))));
    } else if (it.type === 'note') {
      out.push(h('div', { class: 'msg droid note', title: clock(it.t) }, h('div', { class: 'who' }, it.author + ' · note on #' + it.task_id), h('div', { class: 'bub' }, md(it.body))));
    } else if (it.type === 'run') {
      const open = expanded.has(it.run_id) || it.status === 'running' || (recent.has(it.run_id) && it.kind !== 'heartbeat');
      if (open && it.has_log) out.push(...runBlock(it, runCache.get(it.run_id), it.status === 'running'));
      else out.push(h('div', { class: 'runh' }, h('button', { onclick: () => { expanded.add(it.run_id); render(); } },
        (it.kind === 'heartbeat' ? '♥ Heartbeat' : 'Run ' + it.run_id + ' · #' + it.task_id) + ' · ' + clock(it.t) + ' · ' + it.status + (it.summary ? ' — ' + it.summary.slice(0, 80) : ''))));
    }
  }
  if (!items.length) out.push(h('div', { class: 'empty' }, 'Nothing here yet. Send ' + d.name + ' a message to give it its first task.'));
  return out;
}

// An open edit of persona/memory/orders/config. While set, polling never redraws the inspector.
// `base` is what the editor started from; the server refuses the save if the file moved on.
let editing = null;
function editor(d) {
  const e = editing;
  const msg = h('div', { class: 'dim', role: 'status' });
  const ta = h('textarea', { class: 'edit', spellcheck: e.tab !== 'config' ? 'true' : 'false', 'aria-label': 'edit ' + e.tab }, e.text);
  const save = h('button', { class: 'btn sm primary', onclick: async () => {
    save.disabled = true; msg.textContent = 'Saving…';
    try {
      await api('/api/droid/save', { droid: e.droid, file: e.tab, content: ta.value, base: e.base });
      editing = null; D.dsig = null; msg.textContent = '';
      await tick(true);
      drawInspector(true);
    } catch (err) {
      msg.textContent = err.message; save.disabled = false;
      if (/edited since/.test(err.message)) fill(tools, cancel, reload, save);
    }
  } }, 'Save');
  ta.addEventListener('input', () => { e.text = ta.value; });
  const cancel = h('button', { class: 'btn sm', onclick: () => { editing = null; drawInspector(true); } }, 'Cancel');
  const reload = h('button', { class: 'btn sm', onclick: () => { const cur = D.data.d[e.tab] || ''; editing = { ...e, base: cur, text: cur }; drawInspector(true); } }, 'Discard mine, reload');
  const tools = h('span', { class: 'row' }, cancel, save);
  return [h('div', { class: 'row' }, h('b', {}, 'Editing ' + e.tab), h('span', { class: 'sp' }), tools), ta, msg];
}

function roadmapBar(rm) {
  if (!rm || !rm.total) return null;
  return [h('div', { class: 'bar-t', style: 'margin-top:8px' }, h('i', { style: 'width:' + Math.round(rm.done / rm.total * 100) + '%' })),
    h('div', { class: 'cap' }, h('span', {}, 'Roadmap ' + rm.done + ' of ' + rm.total), h('span', {}, rm.next ? 'next: ' + rm.next.slice(0, 40) : 'complete'))];
}
const known = name => !!(OV && OV.droids.some(d => d.name === name && d.name !== COORD));
// A roadmap item's assignee, flagged when no droid by that name can take the work.
function assigneeChip(a) {
  return known(a) ? h('a', { class: 'chip', href: '#/droid/' + encodeURIComponent(a) }, avatar(a, 16), a)
    : h('span', { class: 'chip warn', title: 'No droid by this name can take work' }, '@' + a + ' ?');
}
function roadmapList(rm, isGoal) {
  if (!rm || !rm.total) return h('div', { class: 'dim' }, isGoal ? 'No roadmap yet: the coordinator writes one on its first run.' : 'No roadmap yet: the first run writes one into the ledger.');
  const cur = rm.items.findIndex(i => !i.done);
  return h('ul', { class: 'roadmap' }, rm.items.map((i, n) => {
    const text = i.assignee ? i.text.replace(/^@\S+\s*/, '') : i.text;
    return h('li', { class: i.done ? 'done' : n === cur ? 'cur' : '' }, h('span', { class: 'ck' }, i.done ? '✔' : n === cur ? '▸' : '○'),
      h('span', { class: 'tx' }, inline(text)), i.assignee ? assigneeChip(i.assignee) : isGoal && !i.done ? h('span', { class: 'chip warn' }, 'unassigned') : null);
  }));
}
// Who holds a goal now, and whether it goes back to the coordinator when this run ends.
function holder(t) {
  const planning = t.droid === COORD;
  return h('div', { class: 'holder' }, avatar(t.droid, 20, t.status === 'running' ? 'working' : null),
    planning ? [h('b', {}, 'Coordinator'), t.status === 'running' ? ' planning' : t.status === 'blocked' ? ' needs you' : t.status === 'pending' ? ' to plan' : '']
      : [t.status === 'running' ? 'Working: ' : 'With ', h('a', { href: '#/droid/' + encodeURIComponent(t.droid) }, h('b', {}, t.droid))],
    t.handoff ? h('span', { class: 'handoff', title: 'A block, fail or done report: the coordinator wakes when this run ends' }, '→ back to ' + t.handoff + ' after this run') : null);
}
function escalate(t) {
  const why = prompt('Hand #' + t.id + ' to the coordinator to plan across the crew.\nWhy? (optional, it reads this)', '');
  if (why !== null) act('/api/escalate', { id: t.id, why: why.trim() }, () => go('#/task/' + t.id));
}

function inspector(d, o, tl) {
  const tabs = [['overview', 'Overview'], ['persona', 'Persona'], ['memory', 'Memory'], ['standing', 'Orders'], ['config', 'Config']];
  const tasks = (d.tasks || []);
  const active = tasks.filter(t => t.kind !== 'heartbeat' && !['done', 'failed', 'cancelled'].includes(t.status));
  const goal = active.find(t => t.status === 'running') || active.find(t => t.status === 'blocked') || active[0];
  const kv = (k, v) => v == null || v === false ? null : h('div', { class: 'kv' }, h('span', {}, k), h('span', {}, v));
  const hb = d.heartbeat;
  let body;
  if (inspTab === 'overview') {
    const pct = (a, b) => Math.min(100, Math.round(a / b * 100));
    body = [
      goal ? h('div', { class: 'goal' }, h('div', { class: 'k' }, goal.kind === 'goal' ? 'Current goal' : 'Current task'),
        h('a', { href: '#/task/' + goal.id }, h('div', { class: 'ti' }, '#' + goal.id + ' ' + goal.title)),
        roadmapBar((d.roadmaps || {})[goal.id]),
        goal.max_iterations ? [h('div', { class: 'bar-t', style: 'margin-top:8px' }, h('i', { style: 'width:' + pct(goal.iterations, goal.max_iterations) + '%' })),
          h('div', { class: 'cap' }, h('span', {}, 'Run ' + goal.iterations + ' of ' + goal.max_iterations), h('span', {}, goal.status))] : h('div', { class: 'cap' }, h('span', {}, goal.status)),
        goal.budget_usd != null ? [h('div', { class: 'bar-t', style: 'margin-top:8px' }, h('i', { class: goal.cost_usd > goal.budget_usd * .8 ? 'warn' : '', style: 'width:' + pct(goal.cost_usd, goal.budget_usd || 1) + '%' })),
          h('div', { class: 'cap' }, h('span', {}, usd(goal.cost_usd) + ' of ' + usd(goal.budget_usd)), h('span', {}, 'budget'))] : h('div', { class: 'cap' }, h('span', {}, usd(goal.cost_usd) + ' spent'))) :
        h('div', { class: 'goal dim' }, 'Nothing in progress'),
      h('div', { class: 'group' }, kv('Status', d.state), kv('Queue', (d.pending || 0) + ' pending' + (d.blocked ? ', ' + d.blocked + ' blocked' : '')),
        kv('Spend (24h)', usd(d.spend_24h || 0)),
        hb ? kv('Heartbeat', 'every ' + fmtDur(hb.every_s)) : kv('Heartbeat', 'off'),
        hb ? kv('Next check-in', hb.in_active_hours ? ago(hb.next_at, o.now) : 'off-hours ' + hb.active_hours) : null),
      h('div', {}, h('div', { class: 'sec', style: 'padding-left:0' }, 'Last 24 hours'), sparkline(d.activity || [], hue(d.name))),
      h('div', {}, h('div', { class: 'sec', style: 'padding-left:0' }, 'Recent tasks'),
        tasks.length ? h('div', { class: 'mini' }, tasks.slice(0, 8).map(t => h('div', { class: 'li', onclick: goTo('#/task/' + t.id) }, h('span', { class: 'ti' }, '#' + t.id + ' ' + t.title), pill(t.status)))) : h('div', { class: 'dim' }, 'None')),
    ];
  } else {
    const txt = { persona: d.persona, memory: d.memory, standing: d.standing, config: d.config }[inspTab] || '';
    body = editing && editing.droid === d.name && editing.tab === inspTab ? editor(d) : [
      h('div', { class: 'row' }, h('span', { class: 'sp' }),
        h('button', { class: 'btn sm', onclick: () => { editing = { droid: d.name, tab: inspTab, base: txt, text: txt }; drawInspector(true); } }, 'Edit')),
      inspTab === 'config' || !txt.trim() ? h('div', { class: 'doc' }, txt.trim() ? txt : '(empty)') : h('div', { class: 'doc md' }, mdDoc(txt)),
    ];
  }
  return [
    h('div', { class: 'hd' }, avatar(d.name, 56, dispState(d)), h('b', {}, d.name), pill(dispState(d), d.blocked ? 'needs you' : d.state)),
    h('div', { class: 'seg' }, tabs.map(([k, l]) => h('button', { class: inspTab === k ? 'on' : '', disabled: !!editing && editing.droid === d.name, onclick: () => { inspTab = k; drawInspector(); } }, l))),
    body,
  ];
}

let D = null; // current droid view state
// Polling must not clobber a text area being typed in; explicit changes pass force.
function drawInspector(force) {
  if (!D || !D.data) return;
  if (!force && editing && D.insp.querySelector('textarea.edit')) return;
  fill(D.insp, inspector(D.data.d, OV, D.data.tl));
}

async function render() {
  if (!D || !D.data) return;
  const { d, tl } = D.data;
  const nearEnd = D.scroll.scrollHeight - D.scroll.scrollTop - D.scroll.clientHeight < 80;
  const top = D.scroll.scrollTop;
  fill(D.scroll, chatNodes(tl, d));
  if (nearEnd || D.first) D.scroll.scrollTop = D.scroll.scrollHeight; else D.scroll.scrollTop = top;
  D.first = false;
}

function composerTarget(d, tl) {
  const b = tl.blocked[tl.blocked.length - 1];
  if (b) return { mode: 'reply', id: b.id, label: 'Replying to #' + b.id + ' ' + b.title };
  if (d.running) return { mode: 'steer', id: d.running.id, label: 'Message to running task #' + d.running.id };
  return { mode: 'new', label: 'New task for ' + d.name };
}

function droidView(name) {
  const msgBox = h('textarea', { rows: 1, placeholder: 'Message…', 'aria-label': 'message' });
  const send = h('button', { class: 'send', 'aria-label': 'send', disabled: true, type: 'submit' }, '↑');
  const cx = h('div', { class: 'cx' });
  const bar = h('div', { class: 'bar' });
  const banner = h('div', { hidden: true });
  const scroll = h('div', { class: 'scroll', role: 'log', 'aria-live': 'polite' });
  const insp = h('aside', { class: 'insp', 'aria-label': 'Inspector' });
  let forceNew = false;
  const root = h('div', { class: 'dv' },
    h('div', { class: 'chat' }, bar, scroll, banner,
      h('form', { class: 'composer', onsubmit: ev => { ev.preventDefault(); submit(); } }, cx, h('div', { class: 'cbox' }, msgBox, send))),
    insp);
  D = { name, root, scroll, insp, data: null, first: true };
  const target = () => (forceNew ? { mode: 'new', label: 'New task for ' + name } : composerTarget(D.data.d, D.data.tl));
  const sync = () => { send.disabled = !msgBox.value.trim(); msgBox.style.height = 'auto'; msgBox.style.height = Math.min(140, msgBox.scrollHeight) + 'px'; };
  msgBox.addEventListener('input', sync);
  msgBox.addEventListener('keydown', e => { if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) { e.preventDefault(); submit(); } });
  let asGoal = false;
  async function submit() {
    const text = msgBox.value.trim();
    if (!text || !D.data) return;
    const t = target();
    send.disabled = true;
    const r = t.mode === 'new'
      ? await act('/api/give', { droid: name, title: text.split('\n')[0].slice(0, 100), body: text.includes('\n') || text.length > 100 ? text : '', goal: asGoal })
      : await act('/api/msg', { id: t.id, text, no_wake: false });
    if (r && asGoal && t.mode === 'new') { msgBox.value = ''; asGoal = false; go('#/task/' + r.id); return; }
    if (r) { msgBox.value = ''; forceNew = false; asGoal = false; D.first = true; }
    sync();
  }
  function chrome() {
    const { d, tl } = D.data;
    const paused = d.state === 'paused';
    fill(bar, avatar(name, 30, dispState(d)), h('div', {}, h('div', { class: 'ti' }, name), h('div', { class: 'dim' }, stateText(d))),
      h('span', { class: 'sp' }),
      h('button', { class: 'btn sm', onclick: () => act('/api/pause', { droid: name, paused: !paused }) }, paused ? 'Resume' : 'Pause'),
      h('button', { class: 'btn sm', title: 'Toggle inspector', onclick: () => { root.classList.toggle(window.innerWidth <= 1060 ? 'showinsp' : 'noinsp'); } }, '◨'));
    const t = target();
    const b = tl.blocked[tl.blocked.length - 1];
    banner.hidden = !b || forceNew;
    banner.className = b ? 'blocked-banner' : '';
    fill(banner, b && !forceNew ? [h('b', {}, 'Blocked'), h('span', {}, b.result || b.title)] : []);
    msgBox.placeholder = t.mode === 'reply' ? 'Reply to ' + name + '…' : t.mode === 'steer' ? 'Steer ' + name + '…' : 'Give ' + name + ' a task…';
    const alt = composerTarget(d, tl);
    fill(cx, t.label,
      forceNew && alt.mode !== 'new' ? h('a', { href: '#', onclick: e => { e.preventDefault(); forceNew = false; chrome(); } }, 'message #' + alt.id + ' instead')
        : alt.mode !== 'new' ? h('a', { href: '#', onclick: e => { e.preventDefault(); forceNew = true; chrome(); } }, 'new task instead') : null,
      t.mode === 'new' ? h('label', { class: 'row', style: 'gap:4px' }, h('input', { type: 'checkbox', checked: asGoal, onchange: e => { asGoal = e.target.checked; } }), 'as a goal for the crew') : null);
  }
  return {
    root,
    async refresh(first) {
      const wanted = new URLSearchParams((location.hash.split('?')[1] || '')).get('run');
      if (first && wanted) expanded.add(Number(wanted));
      const [d, tl] = await Promise.all([api('/api/droid/' + encodeURIComponent(name)), api('/api/droid/' + encodeURIComponent(name) + '/timeline')]);
      OV.now = tl.now;
      const runs = tl.items.filter(i => i.type === 'run');
      const recent = new Set(runs.filter(r => r.kind !== 'heartbeat').slice(-3).map(r => r.run_id));
      await Promise.all(runs.filter(r => r.has_log && (expanded.has(r.run_id) || recent.has(r.run_id) || r.status === 'running')).map(r => loadRun(r)));
      const sig = JSON.stringify([tl.items, tl.blocked, [...runCache].map(([k, c]) => [k, c.events.length, c.state])]);
      const changed = !D.data || D.sig !== sig;
      const dsig = JSON.stringify(d);
      const dchanged = !D.data || D.dsig !== dsig;
      D.data = { d, tl }; D.sig = sig; D.dsig = dsig;
      chrome();
      if (changed) await render();
      if (dchanged) drawInspector();
      if (first) { sync(); msgBox.focus(); }
    },
  };
}

// ---- tasks ----------------------------------------------------------------------------------
function taskTable(tasks, now) {
  if (!tasks.length) return h('div', { class: 'empty' }, 'No tasks');
  return h('table', {}, h('thead', {}, h('tr', {}, ['', 'Task', 'Status', 'Iter', 'Cost', 'Updated'].map(x => h('th', {}, x)))),
    h('tbody', {}, tasks.map(t => h('tr', { class: 'click', onclick: goTo('#/task/' + t.id) },
      h('td', {}, avatar(t.droid, 22)),
      h('td', {}, h('b', {}, t.title), h('div', { class: 'dim' }, '#' + t.id + ' · ' + t.droid + ' · ' + (t.kind === 'heartbeat' ? '♥ heartbeat' : t.kind) + (t.every_s ? ' ↻' : ''))),
      h('td', {}, pill(t.status)),
      h('td', {}, t.max_iterations ? t.iterations + '/' + t.max_iterations : t.iterations),
      h('td', {}, usd(t.cost_usd) + (t.budget_usd != null ? ' / ' + usd(t.budget_usd) : '')),
      h('td', { class: 'dim' }, ago(t.updated_at, now))))));
}

function tasksView(query) {
  const q = new URLSearchParams(query);
  return {
    async refresh(first) {
      if (!first && hasDraft($view)) return;
      const r = await api('/api/tasks?' + q);
      const sel = (name, opts) => h('select', { onchange: apply, 'aria-label': name }, opts.map(([v, l]) => h('option', { value: v, selected: (q.get(name) || opts[0][0]) === v }, l || v)));
      const droid = sel('droid', [['', 'All droids'], ...OV.droids.map(x => [x.name, x.name])]);
      const status = sel('status', [['active', 'Active'], ['all', 'All'], ...['pending', 'running', 'blocked', 'done', 'failed', 'cancelled'].map(s => [s, s])]);
      const kind = sel('kind', [['any', 'Any kind'], ['task', 'Task'], ['goal', 'Goal'], ['heartbeat', 'Heartbeat']]);
      function apply() {
        const p = new URLSearchParams();
        if (droid.value) p.set('droid', droid.value);
        p.set('status', status.value); p.set('kind', kind.value);
        if (kind.value === 'heartbeat') p.set('heartbeats', '1');
        go('#/tasks?' + p);
      }
      fill($view, h('div', { class: 'page' }, h('h1', {}, 'Tasks'), h('div', { class: 'filters' }, droid, status, kind), taskTable(r.tasks, r.now)));
    },
  };
}

// ---- goals ----------------------------------------------------------------------------------
const OPEN = ['pending', 'running', 'blocked'];
function goalCard(g, now) {
  const rm = g.roadmap, next = rm.items.find(i => !i.done);
  const input = h('input', { type: 'text', placeholder: 'Reply to the ' + (g.droid === COORD ? 'coordinator' : g.droid) + '…', 'aria-label': 'reply' });
  return h('div', { class: 'gcard' + (g.status === 'blocked' ? ' blocked' : '') },
    h('div', { class: 'top' }, h('a', { href: '#/task/' + g.id }, '#' + g.id + ' ' + g.title), pill(g.status, g.status === 'blocked' ? 'needs you' : g.status)),
    holder(g),
    rm.total ? roadmapBar(rm) : h('div', { class: 'cap' }, h('span', {}, 'No roadmap yet'), h('span', {}, '')),
    next ? h('div', { class: 'row' }, h('span', { class: 'dim' }, 'Next'), h('span', { class: 'sp' }, inline(next.assignee ? next.text.replace(/^@\S+\s*/, '') : next.text)),
      next.assignee ? assigneeChip(next.assignee) : h('span', { class: 'chip warn' }, 'unassigned')) : null,
    g.status === 'blocked' && g.result ? h('pre', { class: 'why' }, g.result) : null,
    g.status === 'blocked' ? h('form', { class: 'reply', onsubmit: ev => { ev.preventDefault(); if (input.value.trim()) reply(g.id, input.value).then(() => { input.value = ''; }); } },
      input, h('button', { class: 'btn primary' }, 'Reply')) : null,
    g.last_route && g.status !== 'blocked' ? h('div', { class: 'route', title: ago(g.last_route.created_at, now) }, g.last_route.body) : null,
    h('div', { class: 'foot' }, h('span', {}, 'Runs ' + g.iterations + (g.max_iterations ? '/' + g.max_iterations : '')),
      h('span', {}, usd(g.cost_usd) + (g.budget_usd != null ? ' of ' + usd(g.budget_usd) : '')), h('span', {}, ago(g.updated_at, now))));
}

const goalsView = {
  async refresh(first) {
    if (!first && hasDraft($view)) return;
    const r = await api('/api/goals');
    const open = r.goals.filter(g => OPEN.includes(g.status));
    const blocked = open.filter(g => g.status === 'blocked'), moving = open.filter(g => g.status !== 'blocked');
    const closed = r.goals.filter(g => !OPEN.includes(g.status));
    fill($view, h('div', { class: 'page' },
      h('h1', {}, 'Goals'),
      h('p', { class: 'sub' }, 'Work the coordinator plans and hands to the crew, one roadmap item at a time.'),
      h('details', { open: !r.goals.length }, h('summary', { class: 'sec', style: 'cursor:pointer;padding-left:0' }, 'New goal'), giveForm(OV.droids.map(d => d.name), null, true)),
      blocked.length ? [h('h2', {}, 'Needs you'), h('div', { class: 'gcards' }, blocked.map(g => goalCard(g, r.now)))] : null,
      h('h2', {}, 'In progress'),
      moving.length ? h('div', { class: 'gcards' }, moving.map(g => goalCard(g, r.now))) : h('div', { class: 'list' }, h('div', { class: 'empty' }, 'No goals in progress')),
      closed.length ? [h('h2', {}, 'Finished'), h('table', {}, h('thead', {}, h('tr', {}, ['Goal', 'Status', 'Roadmap', 'Runs', 'Cost', 'Updated'].map(x => h('th', {}, x)))),
        h('tbody', {}, closed.map(g => h('tr', { class: 'click', onclick: goTo('#/task/' + g.id) },
          h('td', {}, h('b', {}, g.title), h('div', { class: 'dim' }, '#' + g.id)), h('td', {}, pill(g.status)),
          h('td', {}, g.roadmap.total ? g.roadmap.done + '/' + g.roadmap.total : '–'), h('td', {}, g.iterations),
          h('td', {}, usd(g.cost_usd)), h('td', { class: 'dim' }, ago(g.updated_at, r.now))))))] : null));
  },
};

// An open edit of a task's instructions or ledger (same conflict rule as droid files).
let tedit = null;
function taskFile(d, file, label, hint) {
  const t = d.task, text = d[file] || '';
  if (tedit && tedit.id === t.id && tedit.file === file) {
    const msg = h('span', { class: 'dim', role: 'status' });
    const ta = h('textarea', { class: 'edit', rows: 16, 'aria-label': 'edit ' + file }, tedit.text);
    ta.addEventListener('input', () => { tedit.text = ta.value; });
    const save = h('button', { class: 'btn sm primary', onclick: async () => {
      save.disabled = true; msg.textContent = 'Saving…';
      try { await api('/api/task/save', { id: t.id, file, content: ta.value, base: tedit.base }); tedit = null; redraw(); }
      catch (e) { msg.textContent = e.message; save.disabled = false; }
    } }, 'Save');
    return [h('div', { class: 'row' }, h('h2', {}, 'Editing ' + label), h('span', { class: 'sp' }),
      h('button', { class: 'btn sm', onclick: () => { tedit = null; redraw(); } }, 'Cancel'), save, msg), ta];
  }
  return [h('div', { class: 'row' }, h('h2', {}, label), h('span', { class: 'dim' }, hint), h('span', { class: 'sp' }),
    h('button', { class: 'btn sm', onclick: () => { tedit = { id: t.id, file, base: text, text }; redraw(); } }, 'Edit')),
    h('div', { class: 'pre doc' }, text.trim() ? text : '(empty)')];
}
// re-render the current view now, even with an editor open
function redraw() { if (view) view.refresh(true).catch(e => showErr(e.message)); }

function taskView(id) {
  return {
    async refresh(first) {
      if (!first && (tedit || hasDraft($view))) return;
      const d = await api('/api/task/' + id);
      const t = d.task, now = d.now;
      const input = h('input', { type: 'text', placeholder: t.status === 'blocked' ? 'Answer…' : 'Message, steer or reopen…' });
      const copy = d.resume_cmd ? h('button', { class: 'btn sm', onclick: ev => navigator.clipboard.writeText(d.resume_cmd).then(() => { ev.target.textContent = 'Copied'; }) }, 'Copy resume command') : null;
      const live = !['done', 'failed', 'cancelled'].includes(t.status);
      const isGoal = t.kind === 'goal';
      const route = isGoal ? d.notes.filter(n => n.route) : [];
      const notes = isGoal ? d.notes.filter(n => !n.route) : d.notes;
      fill($view, h('div', { class: 'page' },
        h('div', { class: 'row' }, avatar(t.droid, 28), h('a', { href: '#/droid/' + encodeURIComponent(t.droid) }, t.droid), pill(t.status), h('span', { class: 'dim' }, t.kind + ' · by ' + t.created_by + ' · ' + ago(t.created_at, now)),
          isGoal ? h('a', { class: 'dim', href: '#/goals' }, 'all goals') : null),
        h('h1', { style: 'margin-top:10px' }, '#' + t.id + ' ' + t.title),
        isGoal && live ? holder(t) : null,
        h('p', { class: 'sub', style: 'margin-top:8px' }, (isGoal ? 'Goal · ' : '') + 'Runs ' + (t.max_iterations ? t.iterations + '/' + t.max_iterations : t.iterations) + ' · ' + usd(t.cost_usd) + (t.budget_usd != null ? ' of ' + usd(t.budget_usd) : '')),
        d.parent ? h('p', {}, 'Parent: ', h('a', { href: '#/task/' + d.parent.id }, '#' + d.parent.id + ' ' + d.parent.title)) : null,
        d.children.length ? h('p', {}, 'Follow-ups: ', d.children.map(c => h('a', { href: '#/task/' + c.id, style: 'margin-right:10px' }, '#' + c.id + ' ' + c.title))) : null,
        t.body ? h('div', { class: 'pre' }, t.body) : null,
        t.result ? [h('h2', {}, 'Result'), h('div', { class: 'pre' }, t.result)] : null,
        h('div', { class: 'row', style: 'margin:12px 0' }, h('a', { class: 'btn primary', href: '#/droid/' + encodeURIComponent(t.droid) }, 'Open conversation'), copy,
          live && t.kind === 'task' ? h('button', { class: 'btn', title: 'Hand it to the coordinator to plan across the crew', onclick: () => escalate(t) }, 'Make it a goal') : null,
          live ? h('button', { class: 'btn danger', onclick: () => { if (confirm('Cancel #' + t.id + (t.status === 'running' ? ' and kill its run' : '') + '?')) act('/api/cancel', { id: t.id, expect: t.status }); } }, 'Cancel task') : null),
        h('form', { class: 'reply', onsubmit: ev => { ev.preventDefault(); if (input.value.trim()) act('/api/msg', { id: t.id, text: input.value, no_wake: false }, () => { input.value = ''; }); } }, input, h('button', { class: 'btn' }, 'Send')),
        t.kind !== 'heartbeat' ? [
          h('h2', {}, 'Roadmap' + (d.roadmap.total ? ' · ' + d.roadmap.done + ' of ' + d.roadmap.total : '')),
          roadmapList(d.roadmap, isGoal),
          isGoal ? [h('h2', {}, 'Hand-offs'), route.length ? h('ul', { class: 'trail' }, route.map(n => h('li', {}, h('span', {}, n.body), h('span', { class: 'dim' }, ago(n.created_at, now)))))
            : h('div', { class: 'dim' }, 'None yet')] : null,
          taskFile(d, 'instructions', 'Instructions', isGoal ? 'yours: every droid on this goal reads it and none can edit it' : 'yours: the droid reads it every run and cannot edit it'),
          taskFile(d, 'ledger', 'Ledger', isGoal ? 'shared by the coordinator and each droid it hands an item to' : 'the droid\'s working memory'),
        ] : null,
        h('h2', {}, 'Notes'),
        notes.length || d.queued.length ? h('div', { class: 'list' }, notes.map(n => h('div', { class: 'li' }, h('b', {}, n.author), h('span', { class: 'ti', style: 'white-space:normal' }, n.body), h('span', { class: 'dim' }, ago(n.created_at, now)))),
          d.queued.map(m => h('div', { class: 'li' }, h('b', {}, 'You'), h('span', { class: 'ti' }, m.body), pill('pending', 'queued')))) : h('div', { class: 'dim' }, 'None'),
        h('h2', {}, 'Runs'),
        d.runs.length ? h('div', { class: 'list' }, d.runs.map(r => h('div', { class: 'li', onclick: goTo('#/droid/' + encodeURIComponent(t.droid) + '?run=' + r.id) },
          h('b', {}, 'Run ' + r.id), h('span', { class: 'dim' }, 'it ' + r.iteration), pill(r.status === 'ok' ? 'done' : r.status === 'error' ? 'failed' : r.status, r.status),
          h('span', { class: 'ti dim' }, r.summary || ''), h('span', { class: 'dim' }, fmtDur((r.ended_at || now) - r.started_at) + ' · ' + usd(r.cost_usd)))))
          : h('div', { class: 'dim' }, 'No runs yet')));
    },
  };
}

// ---- router + polling -------------------------------------------------------------------------
let view = null, timer = null, gen = 0;
function makeView() {
  const [path, query = ''] = (location.hash.slice(1) || '/').split('?');
  const p = path.split('/').filter(Boolean);
  if (!p.length) return fleet;
  if (p[0] === 'tasks') return tasksView(query);
  if (p[0] === 'goals') return goalsView;
  if (p[0] === 'task' && /^\d+$/.test(p[1] || '')) return taskView(p[1]);
  if (p[0] === 'droid' && p[1]) return droidView(decodeURIComponent(p[1]));
  return { async refresh() { fill($view, h('div', { class: 'page empty' }, 'Not found')); } };
}
async function tick(now) {
  const my = gen;
  clearTimeout(timer);
  try {
    OV = await api('/api/overview');
    if (my !== gen) return;
    renderSidebar();
    if (!view) {
      view = makeView(); D = view.root ? D : null;
      if (view.root) $view.replaceChildren(view.root);
      await view.refresh(true);
    } else await view.refresh(false);
    showErr('');
  } catch (e) { showErr(e.message); }
  if (my === gen) timer = setTimeout(tick, 2500);
}
window.addEventListener('hashchange', () => { gen++; view = null; D = null; tedit = null; tick(); });
tick();
