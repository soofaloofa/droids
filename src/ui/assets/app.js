'use strict';
// All dynamic text reaches the DOM through text nodes (h() / textContent): never as HTML.
const TOKEN = document.querySelector('meta[name=token]').content;
const $main = document.getElementById('main');
let timer = null, gen = 0;

function h(tag, attrs, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (v === true) e.setAttribute(k, '');
    else if (v !== false && v != null) e.setAttribute(k, String(v));
  }
  for (const k of kids.flat(Infinity)) if (k != null && k !== false) e.append(k instanceof Node ? k : document.createTextNode(String(k)));
  return e;
}
const link = (href, text) => h('a', { href }, text);
const taskLink = id => link('#/task/' + Number(id), '#' + Number(id));
const droidLink = n => link('#/droid/' + encodeURIComponent(n), n);
const st = s => h('span', { class: 'st-' + String(s).replace(/[^a-z-]/g, '') }, s);

function fmtDur(s) {
  s = Math.max(0, Math.round(s));
  if (s < 60) return s + 's';
  if (s < 3600) return Math.floor(s / 60) + 'm' + (s % 60 ? ' ' + (s % 60) + 's' : '');
  if (s < 86400) return Math.floor(s / 3600) + 'h ' + Math.floor(s % 3600 / 60) + 'm';
  return Math.floor(s / 86400) + 'd ' + Math.floor(s % 86400 / 3600) + 'h';
}
const ago = (t, now) => (t > now ? 'in ' + fmtDur(t - now) : fmtDur(now - t) + ' ago');
const usd = v => '$' + Number(v).toFixed(2);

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
  try { showErr(''); const r = await api(path, body); if (then) then(r); route(); }
  catch (e) { showErr(e.message); }
}

// ---- shared bits ----------------------------------------------------------------------
function taskTable(tasks, now) {
  if (!tasks.length) return h('p', { class: 'dim' }, 'no tasks');
  return h('table', {}, h('tr', {}, ['ID', 'Droid', 'Kind', 'Status', 'Iter', 'Cost', 'Age', 'Title'].map(x => h('th', {}, x))),
    tasks.map(t => h('tr', {},
      h('td', {}, taskLink(t.id)), h('td', {}, droidLink(t.droid)),
      h('td', {}, (t.kind === 'heartbeat' ? '♥' : t.kind) + (t.every_s ? ' ↻' : '')),
      h('td', {}, st(t.status)),
      h('td', {}, t.max_iterations ? t.iterations + '/' + t.max_iterations : t.iterations),
      h('td', {}, usd(t.cost_usd) + (t.budget_usd != null ? ' / ' + usd(t.budget_usd) : '')),
      h('td', { class: 'dim' }, ago(t.updated_at, now)),
      h('td', {}, t.title))));
}

function msgForm(t, label) {
  const ta = h('input', { placeholder: label || 'message to the droid…', size: 50 });
  const noWake = h('input', { type: 'checkbox' });
  return h('form', { class: 'row', onsubmit: ev => {
    ev.preventDefault();
    if (!ta.value.trim()) return;
    act('/api/msg', { id: t.id, text: ta.value, no_wake: noWake.checked }, () => { ta.value = ''; });
  } }, ta, h('label', {}, noWake, ' queue only'), h('button', {}, 'Send'));
}

function cancelButton(t) {
  if (['done', 'failed', 'cancelled'].includes(t.status)) return null;
  const box = h('span', {});
  const ask = () => {
    box.setAttribute('data-confirming', '');
    box.replaceChildren('Cancel #' + t.id + (t.status === 'running' ? ' and kill its run' : '') + '? ',
      h('button', { class: 'danger', onclick: () => act('/api/cancel', { id: t.id, expect: t.status }) }, 'Yes, cancel'), ' ',
      h('button', { onclick: reset }, 'No'));
  };
  const reset = () => box.removeAttribute('data-confirming') || box.replaceChildren(h('button', { class: 'danger', onclick: ask }, 'Cancel task'));
  reset();
  return box;
}

function giveForm(droids, fixed) {
  const sel = fixed ? null : h('select', {}, droids.map(d => h('option', { value: d }, d)));
  const title = h('input', { placeholder: 'title', size: 40 });
  const body = h('textarea', { rows: 3, placeholder: 'details (optional)' });
  const goal = h('input', { type: 'checkbox' });
  const budget = h('input', { type: 'number', step: '0.5', min: '0', placeholder: 'budget $', style: 'width:7rem' });
  const after = h('input', { placeholder: 'after e.g. 30m', size: 12 });
  return h('form', { onsubmit: ev => {
    ev.preventDefault();
    if (!title.value.trim()) return;
    act('/api/give', {
      droid: fixed || sel.value, title: title.value, body: body.value, goal: goal.checked,
      budget: budget.value === '' ? null : Number(budget.value), after: after.value,
    }, r => { title.value = ''; body.value = ''; location.hash = '#/task/' + r.id; });
  } }, h('div', { class: 'row' }, sel, title, h('label', {}, goal, ' goal'), budget, after, h('button', {}, 'Give')), body);
}

// ---- views ----------------------------------------------------------------------------
async function overview() {
  const o = await api('/api/overview');
  const d = o.daemon;
  const needs = o.needs_you.map(t => h('div', { class: 'card' },
    h('div', {}, taskLink(t.id), ' ', droidLink(t.droid), ' ', st(t.status), ' ', t.title),
    t.result ? h('pre', {}, t.result) : null,
    t.status === 'blocked' ? msgForm(t, 'answer…') : null, cancelButton(t)));
  return [
    h('p', {}, 'daemon ', d.running ? h('span', { class: 'st-ok' }, 'running (pid ' + d.pid + ')') : h('span', { class: 'st-failed' }, 'stopped'),
      ' · spent ', usd(o.spend_24h), ' in the last 24h · ', h('span', { class: 'dim mono' }, o.home)),
    h('h2', {}, 'Droids'),
    o.droids.length ? h('table', {}, h('tr', {}, ['Droid', 'State', 'Queue', 'Heartbeat'].map(x => h('th', {}, x))),
      o.droids.map(x => h('tr', {}, h('td', {}, droidLink(x.name)),
        h('td', {}, x.state === 'working' ? h('span', { class: 'st-running' }, 'working ', taskLink(x.running.id)) : st(x.state), x.error ? ' ' + x.error : ''),
        h('td', {}, [x.pending && x.pending + ' pending', x.blocked && x.blocked + ' blocked'].filter(Boolean).join(', ') || '-'),
        h('td', { class: 'dim' }, x.heartbeat ? '♥ every ' + fmtDur(x.heartbeat.every_s) +
          (x.heartbeat.in_active_hours ? ', next ' + ago(x.heartbeat.next_at, o.now) : ' (off-hours ' + x.heartbeat.active_hours + ')') : '-'))))
      : h('p', { class: 'dim' }, 'no droids yet: droid new <name>'),
    h('h2', {}, 'Needs you'), needs.length ? needs : h('p', { class: 'dim' }, 'nothing'),
    h('h2', {}, 'Finished (24h)'), taskTable(o.recent, o.now),
    h('h2', {}, 'Give a task'), o.droids.length ? giveForm(o.droids.map(x => x.name)) : h('p', { class: 'dim' }, 'create a droid first'),
  ];
}

async function tasksView(query) {
  const q = new URLSearchParams(query);
  const [o, r] = await Promise.all([api('/api/overview'), api('/api/tasks?' + q)]);
  const sel = (name, opts) => h('select', { name, onchange: apply }, opts.map(([v, l]) => h('option', { value: v, selected: (q.get(name) || opts[0][0]) === v }, l || v)));
  const hb = h('input', { type: 'checkbox', name: 'heartbeats', checked: q.get('heartbeats') === '1', onchange: apply });
  const droid = sel('droid', [['', 'all droids'], ...o.droids.map(x => [x.name, x.name])]);
  const status = sel('status', [['active', 'active'], ['all', 'all'], ...['pending', 'running', 'blocked', 'done', 'failed', 'cancelled'].map(s => [s, s])]);
  const kind = sel('kind', [['any', 'any kind'], ['task', 'task'], ['goal', 'goal'], ['heartbeat', 'heartbeat']]);
  function apply() {
    const p = new URLSearchParams();
    if (droid.value) p.set('droid', droid.value);
    p.set('status', status.value); p.set('kind', kind.value);
    if (hb.checked) p.set('heartbeats', '1');
    location.hash = '#/tasks?' + p;
  }
  return [h('h1', {}, 'Tasks'), h('div', { class: 'row' }, droid, status, kind, h('label', {}, hb, ' heartbeats')), taskTable(r.tasks, r.now)];
}

let tail = null; // {run, next, lines}
async function taskView(id, runSel) {
  const d = await api('/api/task/' + id);
  const t = d.task;
  const runId = runSel || d.live_run || (d.runs.length ? d.runs[d.runs.length - 1].id : null);
  const meta = [t.droid, t.kind, t.status, 'iterations ' + (t.max_iterations ? t.iterations + '/' + t.max_iterations : t.iterations),
    'cost ' + usd(t.cost_usd) + (t.budget_usd != null ? ' of ' + usd(t.budget_usd) : ''), 'by ' + t.created_by, 'created ' + ago(t.created_at, d.now)];
  const logBox = h('pre', { class: 'tail', id: 'tail' }, 'loading transcript…');
  const resume = d.resume_cmd ? h('p', {}, h('code', { class: 'mono' }, d.resume_cmd), ' ',
    h('button', { onclick: ev => navigator.clipboard.writeText(d.resume_cmd).then(() => { ev.target.textContent = 'copied'; }) }, 'copy')) : null;
  const view = [
    h('h1', {}, '#' + t.id + ' ' + t.title),
    h('p', { class: 'dim' }, [droidLink(t.droid), ' · ', t.kind, ' · ', st(t.status), ' · ', meta.slice(3).join(' · ')]),
    t.parent_id != null && d.parent ? h('p', {}, 'parent: ', taskLink(d.parent.id), ' ', d.parent.title) : null,
    d.children.length ? h('p', {}, 'children: ', d.children.map(c => h('span', {}, taskLink(c.id), ' ', c.title, ' ', st(c.status), '  '))) : null,
    resume,
    t.body ? h('pre', {}, t.body) : null,
    h('div', { class: 'row' }, cancelButton(t)), msgForm(t, t.status === 'blocked' ? 'answer…' : 'message / steer / reopen…'),
    t.result ? [h('h2', {}, 'Result'), h('pre', {}, t.result)] : null,
    h('h2', {}, 'Notes'),
    d.notes.length || d.queued.length ? h('table', {}, d.notes.map(n => h('tr', {}, h('td', { class: 'dim' }, ago(n.created_at, d.now)), h('td', {}, n.author), h('td', {}, n.body))),
      d.queued.map(m => h('tr', {}, h('td', { class: 'dim' }, 'queued'), h('td', {}, 'operator'), h('td', {}, m.body)))) : h('p', { class: 'dim' }, 'none'),
    h('h2', {}, 'Runs'),
    d.runs.length ? h('table', {}, h('tr', {}, ['Run', 'Iter', 'Status', 'Cost', 'Turns', 'Duration', 'Summary', ''].map(x => h('th', {}, x))),
      d.runs.map(r => h('tr', {}, h('td', {}, r.id), h('td', {}, r.iteration), h('td', {}, st(r.status)), h('td', {}, usd(r.cost_usd)),
        h('td', {}, r.turns ?? '-'), h('td', {}, fmtDur((r.ended_at || d.now) - r.started_at)), h('td', {}, r.summary || ''),
        h('td', {}, r.has_log ? link('#/task/' + t.id + '?run=' + r.id, r.id === runId ? 'viewing' : 'transcript') : h('span', { class: 'dim' }, 'no log'))))) : h('p', { class: 'dim' }, 'no runs yet'),
    runId != null ? [h('h2', {}, 'Transcript (run ' + runId + ')'), logBox] : null,
  ];
  return { view, after() { if (runId != null) pumpTail(runId, d.live_run === runId); } };
}

// Live tail: poll the paged transcript API from the last offset; keep going while the run is live.
async function pumpTail(run, live) {
  const my = gen;
  if (!tail || tail.run !== run) tail = { run, next: null, lines: [] };
  const box = document.getElementById('tail');
  if (!box) return;
  const step = async () => {
    if (my !== gen) return;
    try {
      const q = tail.next == null ? '' : '?after=' + tail.next;
      const t = await api('/api/run/' + run + '/transcript' + q);
      if (my !== gen) return;
      if (t.state !== 'ok') { box.textContent = 'transcript ' + t.state + (t.error ? ': ' + t.error : '') + ' (log file pruned or never written)'; return; }
      const atEnd = box.scrollHeight - box.scrollTop - box.clientHeight < 40;
      if (t.skipped && tail.next == null) tail.lines.push('… earlier output skipped (showing the tail) …');
      tail.lines.push(...t.lines);
      if (tail.lines.length > 5000) tail.lines.splice(0, tail.lines.length - 5000);
      tail.next = t.next;
      box.textContent = tail.lines.join('\n') || '(no output yet)';
      if (atEnd) box.scrollTop = box.scrollHeight;
      document.getElementById('live').textContent = t.running && !t.result_seen ? '● live' : '';
      if (t.running && !t.result_seen) setTimeout(step, 1500);
    } catch (e) { showErr(e.message); setTimeout(step, 4000); }
  };
  step();
}

async function droidView(name) {
  const [d, o] = await Promise.all([api('/api/droid/' + encodeURIComponent(name)), api('/api/overview')]);
  const paused = d.state === 'paused';
  return [
    h('h1', {}, d.name), h('p', {}, st(d.state), ' ', h('button', { onclick: () => act('/api/pause', { droid: d.name, paused: !paused }) }, paused ? 'Resume' : 'Pause')),
    h('h2', {}, 'Give a task'), giveForm(null, d.name),
    h('h2', {}, 'Tasks'), taskTable(d.tasks, o.now),
    ...[['Persona', d.persona], ['Standing orders', d.standing], ['Memory', d.memory], ['Config (droid.toml)', d.config]]
      .map(([k, v]) => h('details', {}, h('summary', {}, k), h('pre', {}, v || '(empty)'))),
  ];
}

// ---- router ---------------------------------------------------------------------------
async function route() {
  const my = ++gen;
  clearTimeout(timer);
  const [path, query = ''] = (location.hash.slice(1) || '/').split('?');
  const parts = path.split('/').filter(Boolean);
  // don't clobber a form being filled in, or an open cancel confirmation, with a poll refresh
  const keep = (document.activeElement && ['INPUT', 'TEXTAREA', 'SELECT'].includes(document.activeElement.tagName)) ||
    [...$main.querySelectorAll('input,textarea')].some(e => e.type !== 'checkbox' && e.value) || $main.querySelector('[data-confirming]');
  try {
    let content, after, poll = 3000;
    if (!parts.length) content = await overview();
    else if (parts[0] === 'tasks') content = await tasksView(query);
    else if (parts[0] === 'task' && /^\d+$/.test(parts[1] || '')) {
      const run = Number(new URLSearchParams(query).get('run')) || null;
      const r = await taskView(parts[1], run); content = r.view; after = r.after; poll = 0; // transcript polls itself
    } else if (parts[0] === 'droid' && parts[1]) content = await droidView(decodeURIComponent(parts[1]));
    else content = h('p', {}, 'not found');
    if (my !== gen) return;
    showErr('');
    if (keep && poll) { /* don't clobber a form being typed in: refresh next tick */ timer = setTimeout(route, poll); return; }
    $main.replaceChildren(...[content].flat(Infinity).filter(n => n != null && n !== false));
    document.getElementById('live').textContent = '';
    if (after) after();
    if (poll) timer = setTimeout(route, poll);
  } catch (e) { showErr(e.message); if (my === gen) timer = setTimeout(route, 5000); }
}
window.addEventListener('hashchange', () => { tail = null; route(); });
route();
