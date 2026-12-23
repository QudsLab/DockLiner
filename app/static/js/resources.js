/* Resource monitor of the Dashboard: live tiles, history charts and the container cards. */
(() => {
  const root = document.getElementById('monitor');
  const $ = id => document.getElementById(id);
  const NS = 'http://www.w3.org/2000/svg';
  const el = (tag, attrs, parent) => {
    const e = document.createElementNS(NS, tag);
    for(const k in attrs) e.setAttribute(k, attrs[k]);
    if(parent) parent.appendChild(e);
    return e;
  };
  const node = (tag, cls, text, parent) => {
    const e = document.createElement(tag);
    if(cls) e.className = cls;
    if(text !== undefined) e.textContent = text;
    if(parent) parent.appendChild(e);
    return e;
  };

  function bytes(v){
    if(v === null || v === undefined) return '-';
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let i = 0;
    while(v >= 1024 && i < 4){ v /= 1024; i++; }
    return (v >= 100 || i === 0 ? Math.round(v) : v.toFixed(1)) + ' ' + units[i];
  }
  const rate = v => v === null || v === undefined ? '-' : bytes(v) + '/s';
  const percent = v => v === null || v === undefined ? '-' : (v >= 10 ? v.toFixed(0) : v.toFixed(1)) + '%';
  const plain = v => v === null || v === undefined ? '-' : v.toFixed(2);

  const CHARTS = {
    cpu: {title: 'CPU', unit: percent, max: 100, series: [['cpu', 'Average'], ['cpu_max', 'Peak']]},
    ram: {title: 'Memory', unit: percent, max: 100, series: [['ram', 'Average'], ['ram_max', 'Peak']]},
    net: {title: 'Network', unit: rate, series: [['net_in', 'Received'], ['net_out', 'Sent']]},
    io: {title: 'Disk activity', unit: rate, series: [['disk_read', 'Read'], ['disk_write', 'Written']]},
    disk: {title: 'Disk space used', unit: percent, max: 100, host: true, series: [['disk', 'Used']]},
    load: {title: 'System load', unit: plain, host: true, series: [['load', 'Load (1 minute)']]},
  };

  let range = '24h', container = '', data = null;
  try{ range = localStorage.getItem('dl-monitor-range') || range; }catch(e){}
  if(!root.querySelector(`[data-range="${range}"]`)) range = '24h';

  const two = n => String(n).padStart(2, '0');
  const clock = d => two(d.getHours()) + ':' + two(d.getMinutes());
  const day = d => d.toLocaleDateString(undefined, {day: 'numeric', month: 'short'});
  const when = ts => { const d = new Date(ts * 1000); return day(d) + ' ' + clock(d); };

  function niceMax(v, base){
    if(!v) return 1;
    const b = base || 10, p = Math.pow(b, Math.floor(Math.log(v) / Math.log(b)));
    const steps = b === 1024 ? [1, 2, 5, 10, 20, 50, 100, 200, 500, 1024] : [1, 2, 4, 5, 10];
    return (steps.find(s => s * p >= v) || b) * p;
  }

  function draw(key){
    const c = CHARTS[key], card = $('chart-' + key);
    card.hidden = !!(c.host && container);
    if(card.hidden || !data) return;
    const box = card.querySelector('.chart-plot'), width = box.clientWidth, height = 170;
    const m = {l: 58, r: 10, t: 10, b: 24};
    const at = c.series.map(s => data.columns.indexOf(s[0]));
    const points = data.points;
    const unit = container && key === 'ram' ? bytes : c.unit;
    const values = points.flatMap(p => at.map(i => p[i])).filter(v => v !== null);
    const top = unit === c.unit && c.max && !container ? c.max : niceMax(Math.max(0, ...values), unit === rate || unit === bytes ? 1024 : 10);
    const x = ts => m.l + (ts - data.from) / (data.to - data.from) * (width - m.l - m.r);
    const y = v => m.t + (1 - Math.min(v, top) / top) * (height - m.t - m.b);
    box.textContent = '';
    card.querySelector('.chart-now').textContent = values.length ? at.map((i, n) => {
      const seen = points.map(p => p[i]).filter(v => v !== null);
      if(!seen.length) return '';
      const peak = c.series[n][1] === 'Peak';
      return (peak ? 'highest ' + unit(Math.max(...seen)) : (c.series.length > 1 && c.series[1][1] !== 'Peak' ? c.series[n][1].toLowerCase() + ' ' : '') + 'average ' + unit(seen.reduce((a, b) => a + b, 0) / seen.length));
    }).filter(Boolean).join(', ') : '';
    if(!values.length){ node('div', 'chart-empty', 'Nothing recorded in this period yet.', box); return; }

    const svg = el('svg', {width, height, viewBox: `0 0 ${width} ${height}`, role: 'img', tabindex: 0,
      'aria-label': c.title + ', ' + card.querySelector('.chart-now').textContent + '. Use the left and right arrow keys to read the values.'}, box);
    for(let i = 0; i <= 2; i++){
      const v = top * i / 2;
      el('line', {x1: m.l, x2: width - m.r, y1: y(v), y2: y(v), class: i ? 'grid-line' : 'axis-line'}, svg);
      el('text', {x: m.l - 8, y: y(v) + 4, 'text-anchor': 'end', class: 'tick'}, svg).textContent = unit(v).replace(/\.0+(?!\d)/, '');
    }
    const ticks = Math.max(2, Math.min(6, Math.floor((width - m.l) / 90)));
    for(let i = 0; i < ticks; i++){
      const ts = data.from + (data.to - data.from) * i / (ticks - 1), d = new Date(ts * 1000);
      el('text', {x: x(ts), y: height - 6, 'text-anchor': i === 0 ? 'start' : i === ticks - 1 ? 'end' : 'middle', class: 'tick'}, svg)
        .textContent = data.to - data.from > 2 * 86400 ? day(d) : clock(d);
    }
    // Peak first, so the average stays on top. A gap in the record stays a gap in the line.
    [...at.keys()].reverse().forEach(n => {
      let path = '', last = null;
      points.forEach((p, k) => {
        const v = p[at[n]];
        if(v === null){ last = null; return; }
        const joined = last !== null && p[0] - last <= data.step * 2.5;
        const next = points[k + 1];
        const alone = !joined && !(next && next[at[n]] !== null && next[0] - p[0] <= data.step * 2.5);
        path += (joined ? 'L' : 'M') + x(p[0]).toFixed(1) + ' ' + y(v).toFixed(1) + (alone ? 'h.01' : '');
        last = p[0];
      });
      el('path', {d: path, class: 'series s' + (n + 1)}, svg);
    });

    const cross = el('line', {y1: m.t, y2: height - m.b, class: 'cross', visibility: 'hidden'}, svg);
    const dots = at.map((_, n) => el('circle', {r: 4, class: 'dot s' + (n + 1), visibility: 'hidden'}, svg));
    const tip = node('div', 'chart-tip', undefined, box);
    tip.hidden = true;
    let chosen = points.length - 1;
    const show = k => {
      chosen = Math.max(0, Math.min(points.length - 1, k));
      const p = points[chosen], px = x(p[0]);
      cross.setAttribute('x1', px); cross.setAttribute('x2', px); cross.setAttribute('visibility', 'visible');
      tip.textContent = '';
      node('div', 'tip-time', when(p[0]), tip);
      at.forEach((i, n) => {
        dots[n].setAttribute('visibility', p[i] === null ? 'hidden' : 'visible');
        if(p[i] !== null){ dots[n].setAttribute('cx', px); dots[n].setAttribute('cy', y(p[i])); }
        const row = node('div', 'tip-row', undefined, tip);
        node('i', 'key s' + (n + 1), undefined, row);
        node('strong', '', unit(p[i]), row);
        node('span', '', c.series[n][1], row);
      });
      tip.hidden = false;
      tip.style.left = Math.max(0, Math.min(width - tip.offsetWidth, px > width / 2 ? px - tip.offsetWidth - 12 : px + 12)) + 'px';
    };
    const hide = () => { tip.hidden = true; cross.setAttribute('visibility', 'hidden'); dots.forEach(d => d.setAttribute('visibility', 'hidden')); };
    svg.addEventListener('pointermove', e => {
      const ts = data.from + (e.clientX - svg.getBoundingClientRect().left - m.l) / (width - m.l - m.r) * (data.to - data.from);
      let best = 0;
      points.forEach((p, k) => { if(Math.abs(p[0] - ts) < Math.abs(points[best][0] - ts)) best = k; });
      show(best);
    });
    svg.addEventListener('pointerleave', hide);
    svg.addEventListener('focus', () => { if(svg.matches(':focus-visible')) show(chosen); });
    svg.addEventListener('blur', hide);
    svg.addEventListener('keydown', e => {
      const by = {ArrowLeft: -1, ArrowRight: 1}[e.key];
      if(by){ e.preventDefault(); show(chosen + by); }
    });
  }

  function drawTable(){
    if(!$('monitorTable').open || !data) return;
    const names = {ts: 'Time', cpu: 'CPU', cpu_max: 'CPU peak', ram: 'Memory', ram_max: 'Memory peak', disk: 'Disk used', net_in: 'Received', net_out: 'Sent',
      disk_read: 'Read', disk_write: 'Written', swap: 'Swap', load: 'Load'};
    const show = (k, v) => k === 'ts' ? when(v) : /^(net|disk_)/.test(k) ? rate(v) : k === 'load' ? plain(v) : container && /^ram/.test(k) ? bytes(v) : percent(v);
    $('monitorRows').innerHTML = '<thead><tr>' + data.columns.map(k => `<th>${names[k]}</th>`).join('') + '</tr></thead><tbody>' +
      [...data.points].reverse().map(p => '<tr>' + p.map((v, i) => `<td>${escapeHtml(show(data.columns[i], v))}</td>`).join('') + '</tr>').join('') + '</tbody>';
  }

  /* One card for each container: what it uses now, and the averages of the chosen period. */
  let period = [], current = null;
  function drawContainers(list){
    period = list;
    drawCards();
    const select = $('monitorOf'), names = list.map(c => c.name);
    if(container && !names.includes(container)) names.push(container);
    select.innerHTML = '<option value="">Whole server</option>' + names.map(n => `<option value="${escapeHtml(n)}">${escapeHtml(n)}</option>`).join('');
    select.value = container;
  }

  const cardOf = new Map();
  function makeCard(name){
    const card = node('button', 'box');
    card.type = 'button'; card.dataset.container = name; card.title = 'Show ' + name + ' in the charts';
    node('span', 'box-name', name, card);
    const parts = {card, note: null};
    for(const [key, label] of [['cpu', 'CPU'], ['ram', 'Memory']]){
      const line = node('span', 'box-line', undefined, card);
      node('span', '', label, line);
      parts[key] = node('strong', '', '-', line);
      parts[key + 'Bar'] = node('i', '', undefined, node('span', 'meter', undefined, card));
    }
    parts.note = node('span', 'box-note', '', card);
    return parts;
  }
  function drawCards(){
    const home = $('monitorContainers'), live = (current && current.containers) || {}, total = current && current.ram_total;
    const seen = new Map(period.map(c => [c.name, c]));
    Object.keys(live).forEach(n => { if(!seen.has(n)) seen.set(n, {name: n}); });
    if(!seen.size){ home.innerHTML = '<p class="monitor-note">No container was running in this period.</p>'; cardOf.clear(); return; }
    if(!cardOf.size) home.textContent = '';
    for(const [name, c] of cardOf) if(!seen.has(name)){ c.card.remove(); cardOf.delete(name); }
    const share = {}, top = {};
    for(const n in live) share[n] = {cpu: live[n].cpu, ram: total && live[n].ram !== null ? live[n].ram / total * 100 : null};
    // Red: the container that uses the most right now (when it is worth a look), and any that takes half of the server or nearly all of its own limit.
    for(const k of ['cpu', 'ram']) top[k] = Object.keys(share).filter(n => share[n][k] >= 5).sort((a, b) => share[b][k] - share[a][k])[0];
    for(const [name, past] of seen){
      if(!cardOf.has(name)){ const made = makeCard(name); cardOf.set(name, made); home.appendChild(made.card); }
      const c = cardOf.get(name), now = live[name];
      c.card.classList.toggle('is-off', !!current && !now);
      const full = now && now.ram_limit ? now.ram / now.ram_limit * 100 : 0;
      for(const k of ['cpu', 'ram']){
        const v = now ? share[name][k] : null, high = v !== null && (top[k] === name || v >= 50 || (k === 'ram' && full >= 85));
        c[k].textContent = !now ? '-' : (k === 'cpu' ? percent(now.cpu) : bytes(now.ram)) + (high ? (top[k] === name ? ' · highest' : ' · high') : '');
        c[k + 'Bar'].style.width = v === null ? 0 : Math.max(2, Math.min(100, v)) + '%';
        c[k + 'Bar'].className = high ? 'bad' : '';
      }
      const was = past.last_seen ? 'Average ' + percent(past.cpu) + ', ' + bytes(past.ram) : 'New';
      c.note.textContent = current && !now ? 'Not running. ' + was : was;
    }
  }
  let asking = false;
  async function liveContainers(){
    if(asking) return;
    asking = true;
    try{
      const r = await fetch('/api/overview/resources/containers', {cache: 'no-store', signal: AbortSignal.timeout(8000)});
      if(r.ok && !r.redirected){
        const d = await r.json();
        // The first answer comes before Docker has said anything: that is not "all stopped".
        if(Object.keys(d.containers).length || current || ++quiet > 4){ current = d; drawCards(); }
      }
    }catch(e){}finally{ asking = false; }
  }
  let quiet = 0;

  function drawAll(){
    Object.keys(CHARTS).forEach(draw);
    drawTable();
    const since = data && data.recorded_since;
    $('monitorNote').textContent = !since ? 'Recording has started. The first point appears within a minute or two.'
      : 'Recorded since ' + when(since) + '. Kept for ' + data.keep_days + ' days.' + (container ? ' CPU: 100% is all cores together.' : '');
  }

  let run = 0;
  async function load(){
    const mine = ++run;
    $('monitorCharts').classList.add('is-loading');
    try{
      const get = async c => {
        const r = await fetch('/api/overview/resources?' + new URLSearchParams({range, container: c}), {cache: 'no-store'});
        if(!r.ok || r.redirected) throw new Error('The server answered ' + r.status);
        return r.json();
      };
      const [server, one] = await Promise.all([get(''), container ? get(container) : null]);
      if(mine !== run) return;
      data = one || server;
      drawContainers(server.containers);
      drawAll();
    }catch(e){
      if(mine === run) $('monitorNote').textContent = 'Could not load the history. ' + e.message;
    }finally{ if(mine === run) $('monitorCharts').classList.remove('is-loading'); }
  }

  function tile(id, value, sub, part){
    const t = $('now-' + id);
    t.querySelector('.value').textContent = value;
    t.querySelector('.sub').textContent = sub;
    const bar = t.querySelector('.meter i');
    if(bar){
      bar.style.width = Math.min(100, part || 0) + '%';
      bar.className = part >= 90 ? 'bad' : part >= 75 ? 'warn' : '';
    }
  }
  async function live(){
    try{
      const r = await fetch('/api/overview/resources/live', {cache: 'no-store'});
      if(!r.ok || r.redirected) return;
      const {now, server: s} = await r.json();
      const n = now || {}, ram = s.ram_used / s.ram_total * 100, disk = s.disk_used / s.disk_total * 100;
      const state = v => v >= 90 ? ', very high' : v >= 75 ? ', high' : '';
      tile('cpu', percent(n.cpu), s.cores + ' cores' + state(n.cpu), n.cpu);
      tile('ram', percent(ram), bytes(s.ram_used) + ' of ' + bytes(s.ram_total) + state(ram), ram);
      tile('disk', percent(disk), bytes(s.disk_used) + ' of ' + bytes(s.disk_total) + state(disk), disk);
      tile('net', rate(n.net_in), 'received, ' + rate(n.net_out) + ' sent');
      tile('io', rate(n.disk_read), 'read, ' + rate(n.disk_write) + ' written');
      const up = Math.floor(Date.now() / 1000 - s.up_since), days = Math.floor(up / 86400), hours = Math.floor(up % 86400 / 3600);
      tile('up', days ? days + 'd ' + hours + 'h' : hours + 'h ' + Math.floor(up % 3600 / 60) + 'm', 'since ' + when(s.up_since));
    }catch(e){}
  }

  root.addEventListener('click', e => {
    const b = e.target.closest('[data-range]'), c = e.target.closest('[data-container]');
    if(b){
      range = b.dataset.range;
      try{ localStorage.setItem('dl-monitor-range', range); }catch(err){}
      mark(); load();
    }
    if(c){ container = c.dataset.container; $('monitorOf').value = container; load(); $('monitorCharts').scrollIntoView({behavior: 'smooth', block: 'center'}); }
  });
  const mark = () => root.querySelectorAll('[data-range]').forEach(b => b.setAttribute('aria-pressed', b.dataset.range === range));
  $('monitorOf').addEventListener('change', e => { container = e.target.value; load(); });
  $('monitorTable').addEventListener('toggle', drawTable);

  $('monitorCharts').innerHTML = Object.entries(CHARTS).map(([key, c]) => `<figure class="chart" id="chart-${key}">
    <figcaption><strong>${c.title}</strong><span class="chart-now"></span></figcaption>
    ${c.series.length > 1 ? '<div class="chart-legend">' + c.series.map((s, n) => `<span><i class="key s${n + 1}"></i>${s[1]}</span>`).join('') + '</div>' : ''}
    <div class="chart-plot"></div></figure>`).join('');
  let resized = null, lastWidth = 0;
  new ResizeObserver(() => {
    const w = $('monitorCharts').clientWidth;
    if(w === lastWidth) return;
    lastWidth = w;
    clearTimeout(resized); resized = setTimeout(() => data && Object.keys(CHARTS).forEach(draw), 80);
  }).observe($('monitorCharts'));

  mark(); live(); load(); liveContainers();
  autoRefresh(1500, liveContainers);
  autoRefresh(5000, live);
  // Not while someone reads a value: drawing again would take the tooltip away.
  autoRefresh(60000, () => { if(!root.querySelector('.chart-tip:not([hidden])')) load(); });
})();
