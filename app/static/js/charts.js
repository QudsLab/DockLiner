/* Line charts over time, one under the other, that share one crosshair and one chosen moment. */
function timeCharts(home, defs, {pick, height = 104} = {}){
  const NS = 'http://www.w3.org/2000/svg', M = {l: 62, r: 12, t: 8, b: 6};
  const el = (tag, a, up) => { const e = document.createElementNS(NS, tag); for(const k in a) e.setAttribute(k, a[k]); if(up) up.append(e); return e; };
  let data = null, chosen = null, over = null, parts = [];
  home.classList.add('viz');
  const two = n => String(n).padStart(2, '0');
  const label = (ts, span) => { const d = new Date(ts * 1000); return span > 2 * 86400 ? d.toLocaleDateString(undefined, {day: 'numeric', month: 'short'}) : two(d.getHours()) + ':' + two(d.getMinutes()); };
  const nice = (v, bytes) => { if(!v) return 1; const b = bytes ? 1024 : 10, p = Math.pow(b, Math.floor(Math.log(v) / Math.log(b))); return ((bytes ? [1, 2, 5, 10, 20, 50, 100, 200, 500, 1024] : [1, 2, 4, 5, 10]).find(s => s * p >= v) || b) * p; };
  const nearest = ts => { let lo = 0, hi = data.points.length - 1; while(lo < hi){ const m = (lo + hi) >> 1; if(data.points[m][0] < ts) lo = m + 1; else hi = m; } return lo && ts - data.points[lo - 1][0] < data.points[lo][0] - ts ? lo - 1 : lo; };
  function draw(){
    if(!data) return;
    const width = home.clientWidth, span = data.to - data.from, inner = width - M.l - M.r;
    home.textContent = ''; parts = [];
    const x = ts => M.l + (ts - data.from) / span * inner;
    defs.forEach((c, n) => {
      const at = c.series.map(s => data.columns.indexOf(s[0])), last = n === defs.length - 1, tall = height + (last ? 20 : 0);
      const seen = at.map(i => data.points.map(p => p[i]).filter(v => v !== null)), all = seen.flat();
      let max = 0; for(const v of all) if(v > max) max = v;
      const top = c.max || nice(max, c.bytes), y = v => M.t + (1 - Math.min(v, top) / top) * (height - M.t - M.b);
      const head = document.createElement('div'); head.className = 'head';
      head.innerHTML = `<b>${c.title}</b>` + (c.series.length > 1 ? c.series.map((s, i) => `<span><i class="key s${i + 1}"></i>${s[1]}</span>`).join('') : '') + '<span class="now"></span>';
      const box = document.createElement('div'); box.className = 'plot';
      home.append(head, box);
      const svg = el('svg', {width, height: tall, viewBox: `0 0 ${width} ${tall}`, role: 'img', tabindex: 0, 'aria-label': c.title + '. Left and right arrow keys move, Enter opens the moment.'}, box);
      for(const f of [0, .5, 1]){ el('line', {x1: M.l, x2: width - M.r, y1: y(top * f), y2: y(top * f), class: f ? 'grid-line' : 'axis-line'}, svg); el('text', {x: M.l - 8, y: y(top * f) + 4, 'text-anchor': 'end', class: 'tick'}, svg).textContent = c.unit(top * f).replace(/\.0+(?!\d)/, ''); }
      if(last){ const k = Math.max(2, Math.min(8, Math.floor(inner / 90))); for(let i = 0; i < k; i++){ const ts = data.from + span * i / (k - 1); el('text', {x: x(ts), y: tall - 4, 'text-anchor': i ? i === k - 1 ? 'end' : 'middle' : 'start', class: 'tick'}, svg).textContent = label(ts, span); } }
      if(!all.length) el('text', {x: M.l + inner / 2, y: height / 2 + 4, 'text-anchor': 'middle', class: 'tick'}, svg).textContent = 'Nothing recorded in this period';
      [...at.keys()].reverse().forEach(i => {
        let path = '', before = null;
        data.points.forEach((p, k) => {
          const v = p[at[i]]; if(v === null){ before = null; return; }
          const joined = before !== null && p[0] - before <= data.step * 2.5, next = data.points[k + 1];
          path += (joined ? 'L' : 'M') + x(p[0]).toFixed(1) + ' ' + y(v).toFixed(1) + (!joined && !(next && next[at[i]] !== null && next[0] - p[0] <= data.step * 2.5) ? 'h.01' : '');
          before = p[0];
        });
        el('path', {d: path, class: 'series s' + (i + 1)}, svg);
      });
      if(!n) for(const e of data.events || []) if(e.at >= data.from && e.at <= data.to && e.kind !== 'action'){ const m = el('circle', {cx: x(e.at), cy: M.t, r: 3.5, class: 'mark' + (e.bad ? ' bad' : '')}, svg); el('title', {}, m).textContent = moment(e.at) + '. ' + e.text; }
      const line = cls => el('line', {y1: M.t, y2: height - M.b, class: cls, visibility: 'hidden'}, svg);
      const part = {c, at, seen, picked: line('picked'), cross: line('cross'), now: head.querySelector('.now')};
      parts.push(part);
      const under = e => data.points.length ? nearest(data.from + (e.clientX - svg.getBoundingClientRect().left - M.l) / inner * span) : null;
      svg.addEventListener('pointermove', e => hover(under(e)));
      svg.addEventListener('pointerleave', () => hover(null));
      svg.addEventListener('click', e => { const k = under(e); if(k !== null && pick) pick(data.points[k][0]); });
      svg.addEventListener('keydown', e => { const by = {ArrowLeft: -1, ArrowRight: 1}[e.key]; if(by && data.points.length){ e.preventDefault(); hover(Math.max(0, Math.min(data.points.length - 1, (over ?? data.points.length) + by))); } if(e.key === 'Enter' && over !== null && pick) pick(data.points[over][0]); });
      svg.addEventListener('blur', () => hover(null));
    });
    parts.x = x;
    hover(null); mark();
  }
  function hover(k){
    over = k;
    for(const p of parts){
      const row = k === null ? null : data.points[k];
      p.cross.setAttribute('visibility', row ? 'visible' : 'hidden');
      if(row){ p.cross.setAttribute('x1', parts.x(row[0])); p.cross.setAttribute('x2', parts.x(row[0])); }
      p.now.textContent = row ? moment(row[0]) + ': ' + p.at.map((i, n) => (p.c.series.length > 1 ? p.c.series[n][1].toLowerCase() + ' ' : '') + p.c.unit(row[i])).join(', ')
        : p.seen.map((v, n) => !v.length ? '' : p.c.series[n][1] === 'Peak' ? 'highest ' + p.c.unit(v.reduce((a, b) => Math.max(a, b))) : p.c.sum ? (p.c.series.length > 1 ? p.c.series[n][1].toLowerCase() + ' ' : '') + 'total ' + p.c.unit(v.reduce((a, b) => a + b, 0)) : (p.c.series.length > 1 && p.c.series[1][1] !== 'Peak' ? p.c.series[n][1].toLowerCase() + ' ' : '') + 'average ' + p.c.unit(v.reduce((a, b) => a + b, 0) / v.length)).filter(Boolean).join(', ');
    }
  }
  function mark(){
    for(const p of parts){ const on = chosen !== null && data && chosen >= data.from && chosen <= data.to; p.picked.setAttribute('visibility', on ? 'visible' : 'hidden'); if(on){ p.picked.setAttribute('x1', parts.x(chosen)); p.picked.setAttribute('x2', parts.x(chosen)); } }
  }
  let wide = 0;
  new ResizeObserver(() => { if(home.clientWidth && home.clientWidth !== wide){ wide = home.clientWidth; draw(); } }).observe(home);
  return {show(d){ data = d; draw(); }, choose(ts){ chosen = ts; mark(); }};
}
