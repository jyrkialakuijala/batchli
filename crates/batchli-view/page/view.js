'use strict';
// Fetches what batchli-relay measures, lets the WebAssembly module replay the journal, and draws the result.
{
const GIB = 2 ** 30, BINS = 200, PERIOD = 2, SMOOTH = 10; // SMOOTH: time constant in seconds of the processor use
const $ = id => document.getElementById(id);
const esc = s => String(s).replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`);
const gib = b => b === 0 ? '0' : b < GIB / 10 ? Math.ceil(b / 2 ** 20) + ' MiB' : (b / GIB).toFixed(b < 10 * GIB ? 1 : 0) + ' GiB';
const seconds = s => (s < 10 ? s.toFixed(1) : Math.round(s)) + ' s';
const clock = t => new Date(t * 1000).toLocaleString([], {...(now.time - t > 64800 ? {month: 'short', day: 'numeric'} : {}), hour: '2-digit', minute: '2-digit', hour12: false});
const plural = (n, word) => `${n} ${word}${n === 1 ? '' : 's'}`;
const short = path => path.split('/').pop() || path;
const colour = p => `var(--p${Math.min(p, 7)})`;
let wasm, now, picture, offset = 0, what = 'memory', span = 3600, opened = new Set(), used = {}, last = {};

const read = length => new TextDecoder().decode(new Uint8Array(wasm.memory.buffer, wasm.output(), length));

async function get(path) {
  const r = await fetch(path, {signal: AbortSignal.timeout(10000)});
  if (!r.ok) throw Error(await r.text());
  return r;
}

async function readJournal(size) {
  if (size < offset) { wasm.reset(); offset = 0; }
  while (offset < size) {
    const r = await get('journal?from=' + offset), next = +r.headers.get('X-Next');
    const bytes = new Uint8Array(await r.arrayBuffer());
    if (next <= offset) break; // the last line is still being written
    const at = wasm.input(bytes.length);
    new Uint8Array(wasm.memory.buffer, at, bytes.length).set(bytes);
    const wrong = wasm.journal();
    if (wrong) { const text = read(wrong); wasm.reset(); offset = 0; throw Error('The journal cannot be read: ' + text); }
    offset = next;
  }
}

const busyThreads = j => used[j.unit] ?? (now.jobs[j.unit]?.cpu ?? 0) / Math.max(1, now.time - j.started); // at first, the mean so far
/** Processor use of each job, in threads: a leaky integrator over the measurements. */
function measure() {
  const all = {};
  for (const [unit, j] of Object.entries(now.jobs)) {
    const old = last[unit], dt = old ? now.time - old.time : 0;
    if (dt > 0) {
      const rate = Math.max(0, j.cpu - old.cpu) / dt, keep = Math.exp(-dt / SMOOTH);
      all[unit] = used[unit] === undefined ? rate : keep * used[unit] + (1 - keep) * rate;
    } else all[unit] = used[unit];
    if (dt > 0 || !old) last[unit] = {time: now.time, cpu: j.cpu};
  }
  for (const u in last) if (!now.jobs[u]) delete last[u];
  used = all;
}

/** Add what only the service knows. Both lists have the same order. */
function describe() {
  let at = 0;
  for (const line of now.status) {
    const i = picture.runs.findIndex((r, i) => i >= at && !r.ended && line.startsWith(`${r.name} project=${picture.projects[r.project]} state=`));
    if (i < 0) continue;
    const r = picture.runs[i];
    r.waits = (line.match(/ waiting_for=(\S+)/) || [])[1]?.replaceAll('_', ' ');
    r.left = (line.match(/ time_left=(\S+)\.\.(\S+)/) || []).slice(1).map(Number);
    at = i + 1;
  }
}

function meters() {
  const by = picture.projects.map(() => ({cap: 0, use: 0, cpus: 0, busy: 0}));
  let jobs = 0;
  for (const r of picture.runs) for (const j of r.jobs) {
    const p = by[r.project];
    jobs++; p.cap += j.cap; p.cpus += r.cpus;
    p.use += Math.min(j.cap, now.jobs[j.unit]?.memory ?? 0); p.busy += busyThreads(j);
  }
  const sum = k => by.reduce((s, p) => s + p[k], 0), cap = sum('cap'), use = sum('use'), cpus = sum('cpus');
  const outside = Math.max(0, now.total - now.available - use), unused = Math.min(cap - use, now.available);
  const free = now.available - unused, reserve = Math.min(free, now.pool.reserve);
  const seg = (v, total, style, title) => v > 0 ? `<i style="flex:${v / total} 0 0;${style}" title="${esc(title)}"></i>` : '';
  const hatch = c => `background:repeating-linear-gradient(135deg,${c} 0 3px,var(--bg) 3px 6px)`;
  const field = 'background:var(--line)', grey = 'background:var(--other)';
  const both = (use, cap, total) => by.map((p, i) => {
    const u = Math.min(p[use], p[cap]), n = short(picture.projects[i]), f = use === 'use' ? gib : v => v.toFixed(1) + ' threads';
    return seg(u, total, 'background:' + colour(i), `${n}: ${f(u)} in use`) + seg(p[cap] - u, total, hatch(colour(i)), `${n}: ${f(p[cap] - u)} granted, not in use`);
  }).join('');
  const waiting = picture.runs.filter(r => !r.ended && !r.jobs.length).length;
  $('title').textContent = jobs ? `${plural(jobs, 'job')} hold${jobs === 1 ? 's' : ''} ${gib(cap)} of the ${gib(now.pool.memory)} pool` : waiting ? 'Nothing runs, but work is waiting' : 'Nothing runs or waits';
  $('sub').textContent = `${plural(waiting, 'experiment')} waiting. Measured at ${new Date(now.time * 1000).toLocaleTimeString([], {hour12: false})}. ${gib(now.disk_free)} of disk free.`;
  $('meters').innerHTML =
    `<div class="meter"><p><span>Memory of the queue</span><span class="soft">${gib(use)} in use, ${gib(cap)} granted, ${gib(now.pool.memory)} pool</span></p>
     <div class="bar">${both('use', 'cap', now.pool.memory)}${seg(Math.max(0, now.pool.memory - cap), now.pool.memory, field, 'Not granted')}</div></div>
     <div class="meter"><p><span>Threads of the queue</span><span class="soft">${sum('busy').toFixed(1)} busy, ${cpus} granted, ${now.pool.cpus} pool. Load of the whole computer: ${now.load.toFixed(1)} on ${now.cpus} threads</span></p>
     <div class="bar">${both('busy', 'cpus', now.pool.cpus)}${seg(Math.max(0, now.pool.cpus - cpus), now.pool.cpus, field, 'Not granted')}</div></div>
     <div class="meter"><p><span>Memory of the computer</span><span class="soft">${gib(outside)} used outside the queue, ${gib(now.available)} of ${gib(now.total)} available, ${gib(now.pool.reserve)} reserve</span></p>
     <div class="bar">${seg(outside, now.total, grey, `Outside the queue: ${gib(outside)}`)}${both('use', 'cap', now.total)}${seg(free - reserve, now.total, field, `Can still be granted: ${gib(free - reserve)}`)}${seg(reserve, now.total, hatch('var(--other)'), `Kept free: ${gib(reserve)}`)}</div></div>`;
  const live = picture.projects.map((p, i) => i).filter(i => by[i].cap || picture[what][i].some(v => v));
  $('key').innerHTML = live.map(i => `<span title="${esc(picture.projects[i])}"><i style="background:${colour(i)}"></i>${esc(short(picture.projects[i]))}</span>`).join('') +
    `<span><i style="${hatch('var(--soft)')}"></i>granted, not in use (in the last bar, grey: kept free)</span><span><i style="${field}"></i>not granted</span><span><i style="${grey}"></i>outside the queue</span>`;
}

function choices() {
  const row = (id, all, value, set) => {
    $(id).innerHTML = all.map(([v, t]) => `<button aria-pressed="${v === value()}" data-v="${v}">${t}</button>`).join('');
    $(id).onclick = e => {
      const b = e.target.closest('button');
      if (!b) return;
      set(b.dataset.v);
      for (const x of $(id).children) x.setAttribute('aria-pressed', x === b);
      draw();
    };
  };
  row('what', [['memory', 'Memory'], ['cpus', 'Threads']], () => what, v => what = v);
  row('window', [[900, '15 min'], [3600, '1 h'], [21600, '6 h'], [86400, '24 h'], [604800, '7 d']], () => span, v => span = +v);
}

const show = v => what === 'memory' ? gib(v) : v.toFixed(1);
let layout;
function chart() {
  const svg = $('svg'), w = svg.clientWidth, h = 240, left = 62, right = 8, top = 14, bottom = 26;
  const pool = now.pool[what], data = picture[what], shown = data.map((_, i) => i).filter(i => data[i].some(v => v > 0));
  $('charttitle').textContent = what === 'memory' ? 'Memory granted over time' : 'Threads granted over time';
  const most = Math.max(pool, ...Array.from({length: BINS}, (_, b) => shown.reduce((s, i) => s + data[i][b], 0))) * 1.04;
  const x = b => left + (w - left - right) * b / BINS, y = v => h - bottom - (h - top - bottom) * v / most;
  const start = now.time - span, base = Array(BINS).fill(0);
  let out = '';
  for (const f of [0, .5, 1]) out += `<line x1="${left}" x2="${w - right}" y1="${y(pool * f)}" y2="${y(pool * f)}" stroke="var(--line)"/><text x="${left - 8}" y="${y(pool * f) + 4}" text-anchor="end">${what === 'memory' ? gib(pool * f) : +(pool * f).toFixed(1)}</text>`;
  const ticks = w < 600 ? 3 : 6;
  for (let i = 0; i <= ticks; i++) out += `<text x="${x(BINS * i / ticks)}" y="${h - 6}" text-anchor="${i === 0 ? 'start' : i === ticks ? 'end' : 'middle'}">${i === ticks ? 'now' : clock(start + span * i / ticks)}</text>`;
  for (const i of shown) {
    let up = '', down = '';
    for (let b = 0; b < BINS; b++) {
      const low = base[b], high = base[b] += data[i][b];
      up += `${b ? 'L' : 'M'}${x(b).toFixed(1)} ${y(high).toFixed(1)}L${x(b + 1).toFixed(1)} ${y(high).toFixed(1)}`;
      down = `L${x(b + 1).toFixed(1)} ${y(low).toFixed(1)}L${x(b).toFixed(1)} ${y(low).toFixed(1)}` + down;
    }
    out += `<path d="${up}${down}Z" fill="${colour(i)}"/>`;
  }
  if (!shown.length) out += `<text x="${(left + w) / 2}" y="${h / 2}" text-anchor="middle">Nothing ran in this time</text>`;
  svg.innerHTML = out + `<line id="cross" y1="${top}" y2="${h - bottom}" stroke="var(--ink)" visibility="hidden"/>`;
  layout = {left, right, w, x, start, shown, data};
}
function hover(e) {
  if (!layout) return;
  const l = layout, px = e.clientX - $('svg').getBoundingClientRect().left;
  const b = Math.floor((px - l.left) / (l.w - l.left - l.right) * BINS), tip = $('tip'), cross = $('cross');
  if (b < 0 || b >= BINS) return leave();
  const at = l.x(b + .5), rows = l.shown.filter(i => l.data[i][b] > 0);
  cross.setAttribute('x1', at); cross.setAttribute('x2', at); cross.setAttribute('visibility', 'visible');
  tip.innerHTML = `<div class="soft">${clock(l.start + span * b / BINS)}, mean of ${seconds(span / BINS)}</div>` +
    (rows.map(i => `<div><i class="dot" style="background:${colour(i)}"></i>${esc(short(picture.projects[i]))}<b>${show(l.data[i][b])}</b></div>`).join('') || '<div>nothing granted</div>');
  tip.hidden = false;
  tip.style.left = Math.max(0, at + tip.offsetWidth + 14 > l.w ? at - tip.offsetWidth - 12 : at + 12) + 'px';
}
function leave() { $('tip').hidden = true; $('cross')?.setAttribute('visibility', 'hidden'); }

function run(r) {
  const c = colour(r.project), part = (n, style, cls = '') => n ? `<i class="${cls}" style="flex:${n} 0 0;${style}"></i>` : '';
  const cap = r.jobs.reduce((s, j) => s + j.cap, 0), use = r.jobs.reduce((s, j) => s + (now.jobs[j.unit]?.memory ?? 0), 0);
  const busy = r.jobs.reduce((s, j) => s + busyThreads(j), 0), rest = r.total - r.done - r.failed - r.jobs.length;
  const progress = `${r.done} of ${r.total} done` + (r.failed ? `, <span class="failed">✕ ${r.failed} failed</span>` : '') + (r.jobs.length ? `, ${r.jobs.length} running` : '');
  const left = r.left?.length ? `${seconds(r.left[0])} to ${seconds(r.left[1])} left` : '';
  const why = r.ended ? r.hold || `ended at ${clock(r.latest)}` : r.waits ? `waits for ${r.waits}` : left || `since ${clock(Math.min(...r.jobs.map(j => j.started), now.time))}`;
  return `<div class="run"><button aria-expanded="${opened.has(r.id)}" data-run="${r.id}">
    <span><strong>${esc(r.name)}</strong>${r.generation > 1 ? ` version ${r.generation}` : ''}<small><i class="dot" style="background:${c};width:9px;height:9px"></i> ${esc(short(picture.projects[r.project]))}</small></span>
    <span><span class="track">${part(r.done, 'background:' + c)}${part(r.failed, 'background:var(--bad)')}${part(r.jobs.length, 'background-color:' + c, 'moving')}${part(rest, '')}</span><small>${progress}</small></span>
    <span class="${r.state === 'failed' ? 'failed' : ''}">${esc(r.state)}<small>${esc(why)}</small></span>
    <span>${r.jobs.length ? `${gib(use)} of ${gib(cap)}<small>${busy.toFixed(1)} of ${plural(r.cpus * r.jobs.length, 'thread')} busy${r.gpus ? `, ${plural(r.gpus * r.jobs.length, 'GPU')}` : ''}</small>` : ''}</span></button>
    ${opened.has(r.id) ? details(r) : ''}</div>`;
}
function details(r) {
  const most = 200, all = JSON.parse(read(wasm.items(r.id, most))), job = Object.fromEntries(r.jobs.map(j => [j.item, j]));
  const rows = all.map(e => {
    const j = e.state === 'running' && job[e.item], m = j && now.jobs[j.unit];
    return `<tr><td>${esc(e.item || '(single command)')}</td><td class="${e.state === 'failed' ? 'failed' : ''}">${r.ended && e.state === 'waiting' ? 'not finished' : e.state}${e.cause && e.cause !== 'ok' ? `<br><small class="soft">${j ? 'before: ' : ''}${esc(e.cause.replaceAll('_', ' '))}${e.end ? ', ' + esc(e.end) : ''}</small>` : ''}</td>
      <td class="n">${j ? seconds(Math.max(0, now.time - j.started)) : e.elapsed !== undefined ? seconds(e.elapsed) : ''}</td>
      <td class="n">${j ? `${gib(m?.memory ?? 0)} of ${gib(j.cap)}` : e.peak !== undefined ? gib(e.peak) : ''}</td><td class="n">${e.attempts || ''}</td><td>${esc(e.values)}</td></tr>`;
  }).join('');
  return `<div class="more"><pre>${esc(r.command)}</pre><p class="soft">Submitted at ${clock(r.submitted)} by ${esc(r.by)}.${r.total > most ? ` The first ${most} of ${r.total} items:` : ''}</p>
    <div class="scroll"><table><tr><th>Item</th><th>State</th><th class="n">Time</th><th class="n">Memory (peak)</th><th class="n">Attempts</th><th>Results</th></tr>${rows}</table></div></div>`;
}

function list(id, runs, none) {
  // Text that is being copied stays, but then the page says that this list is not up to date.
  const chosen = getSelection(), paused = !chosen.isCollapsed && chosen.rangeCount > 0 && chosen.getRangeAt(0).intersectsNode($(id));
  $(id + 'note').textContent = paused ? 'Not updated while text in it is selected' : '';
  if (paused) return;
  const focus = $(id).contains(document.activeElement) && document.activeElement.dataset.run;
  const scrolled = [...$(id).querySelectorAll('.scroll')].map(s => s.scrollLeft);
  $(id).innerHTML = runs.map(run).join('') || `<p class="soft">${none}</p>`;
  $(id).querySelectorAll('.scroll').forEach((s, i) => s.scrollLeft = scrolled[i] ?? 0);
  if (focus) $(id).querySelector(`[data-run="${focus}"]`)?.focus();
}

function draw() {
  if (!now) return;
  picture = JSON.parse(read(wasm.picture(now.time, span, BINS)));
  describe();
  meters();
  if ($('tip').hidden) chart();
  list('active', picture.runs.filter(r => !r.ended), 'Nothing runs or waits.');
  list('ended', picture.runs.filter(r => r.ended), 'Nothing has ended yet.');
}

let busy = false;
async function round() {
  if (busy || document.hidden) return;
  busy = true;
  try {
    const n = await (await get('now')).json();
    await readJournal(n.journal);
    now = n;
    measure();
    draw();
    $('problem').textContent = n.problem ? `The service does not answer (${n.problem}). See: systemctl --user status batchlid` : '';
  } catch (e) {
    $('problem').textContent = (now ? 'Not up to date. ' : '') + e.message;
  }
  busy = false;
}

(async () => {
  try {
    wasm = (await WebAssembly.instantiateStreaming(get('view.wasm'))).instance.exports;
  } catch (e) { $('problem').textContent = 'The page cannot start: ' + e.message; return; }
  choices();
  document.addEventListener('click', e => {
    const id = +e.target.closest('[data-run]')?.dataset.run;
    if (!id) return;
    opened.has(id) ? opened.delete(id) : opened.add(id);
    draw();
  });
  document.addEventListener('visibilitychange', round);
  let selected = false;
  document.addEventListener('selectionchange', () => {
    const was = selected;
    selected = !getSelection().isCollapsed;
    if (was && !selected) setTimeout(draw); // catch up at once
  });
  $('svg').addEventListener('pointermove', hover);
  $('svg').addEventListener('pointerleave', leave);
  new ResizeObserver(() => now && chart()).observe($('chart'));
  await round();
  setInterval(round, PERIOD * 1000);
})();
}
