/* DockLiner shared client helpers.
 *
 * - showToast(): notifications at the top middle, each with a close button.
 * - DLJobs: what is running now, and stopping it after a confirmation.
 * - softRefresh(): re-fetches the current page and swaps only the elements
 *   marked [data-live][id], so state updates never flash the whole page.
 * - autoRefresh(): runs softRefresh on an interval while the tab is visible.
 * - DLUpdate: DockLiner self-update (check, apply, wait for restart).
 */

const TOAST_LOG = 'dl-notifications';
/* Notifications shown in this browser, newest first; the Logs page lists them. */
function shownToasts(){
  try{ return JSON.parse(localStorage.getItem(TOAST_LOG)) || []; }catch(e){ return []; }
}
function showToast(message, type='success') {
  const stack = document.getElementById('toastStack') || (() => {
    const s = document.createElement('div'); s.id='toastStack'; s.className='toast-stack';
    s.setAttribute('role','status'); s.setAttribute('aria-live','polite');
    document.body.appendChild(s); return s;
  })();
  try{ localStorage.setItem(TOAST_LOG, JSON.stringify([{at:new Date().toISOString(), level:type, title:String(message)}, ...shownToasts()].slice(0, 300))); }catch(e){}
  const t = document.createElement('div'); t.className='toast '+type;
  const text = document.createElement('span'); text.textContent = message;
  const x = document.createElement('button'); x.type='button'; x.className='toast-close'; x.setAttribute('aria-label','Close notification'); x.textContent='\u00d7';
  t.append(text, x);
  let timer = null;
  const close = () => { clearTimeout(timer); t.classList.add('toast-out'); setTimeout(() => t.remove(), 200); };
  // An error stays until it is closed; the others wait while the pointer is on them.
  const wait = () => { if(type !== 'error') timer = setTimeout(close, type === 'warn' ? 9000 : 5000); };
  x.onclick = close;
  t.onmouseenter = () => clearTimeout(timer);
  t.onmouseleave = () => { clearTimeout(timer); wait(); };
  while(stack.children.length >= 4) stack.firstElementChild.remove();
  stack.appendChild(t);
  wait();
}

function humanSize(bytes){
  if(!bytes) return '0 B';
  const units=['B','KB','MB','GB'];
  let i=0, size=bytes;
  while(size>=1024 && i<units.length-1){ size/=1024; i++; }
  return size.toFixed(1)+' '+units[i];
}

function escapeHtml(t){
  return String(t ?? '').replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/"/g,'&quot;');
}

function timeAgo(iso){
  if(!iso) return '';
  const s = Math.max(0, (Date.now() - new Date(iso).getTime()) / 1000);
  if(s < 60) return 'just now';
  if(s < 3600) return Math.floor(s/60) + 'm ago';
  if(s < 86400) return Math.floor(s/3600) + 'h ago';
  return Math.floor(s/86400) + 'd ago';
}

/* Put a button into a busy state while an async task runs. */
async function withBusy(btn, fn){
  if(!btn) return fn();
  if(btn.dataset.busy) return;
  btn.dataset.busy = '1';
  btn.classList.add('is-busy');
  btn.disabled = true;
  try { return await fn(); }
  finally { delete btn.dataset.busy; btn.classList.remove('is-busy'); btn.disabled = false; }
}

/* ---------- Flicker-free refresh ---------- */

let __softRefreshing = null;
async function softRefresh(){
  if(__softRefreshing) return __softRefreshing;
  __softRefreshing = (async () => {
    try{
      const r = await fetch(location.href, {headers:{'X-Soft-Refresh':'1'}, credentials:'same-origin', cache:'no-store'});
      if(r.redirected && !r.url.startsWith(location.origin + location.pathname)){ location.href = r.url; return false; }
      if(!r.ok) return false;
      const doc = new DOMParser().parseFromString(await r.text(), 'text/html');
      const live = document.querySelectorAll('[data-live][id]');
      if(!live.length) return false;
      live.forEach(el => {
        const fresh = doc.getElementById(el.id);
        if(!fresh){ el.hidden = true; return; }
        if(fresh.outerHTML === el.outerHTML) return;
        // Leave a region alone while the user is typing inside it.
        if(el.contains(document.activeElement) && /INPUT|TEXTAREA|SELECT/.test(document.activeElement.tagName)) return;
        el.replaceWith(document.importNode(fresh, true));
      });
      document.dispatchEvent(new CustomEvent('dl:refreshed'));
      return true;
    }catch(e){ return false; }
    finally{ setTimeout(() => { __softRefreshing = null; }, 0); }
  })();
  return __softRefreshing;
}

/* Draw one part of a page from a JSON address. The last answer of this tab is drawn at once and
 * replaced when the fresh one arrives. `el` shows the error and a Retry button when there is
 * nothing to draw. Returns a function that loads again; it resolves after drawing. */
function liveData(url, draw, el){
  const key = 'dl:' + url;
  let last = null, running = null, warned = false;
  const show = text => { if(text !== last){ draw(JSON.parse(text)); last = text; } };
  try{ const old = sessionStorage.getItem(key); if(old) show(old); }catch(e){ last = null; }
  const load = async () => {
    try{
      const r = await fetch(url, {cache:'no-store', signal: AbortSignal.timeout ? AbortSignal.timeout(40000) : undefined});
      if(r.redirected){ location.href = '/login'; return; }
      if(!r.ok) throw new Error('The server answered ' + r.status);
      const text = await r.text();
      show(text);
      warned = false;
      try{ sessionStorage.setItem(key, text); }catch(e){}
    }catch(e){
      if(last !== null){ if(!warned) showToast('Could not refresh. This is the last known state.', 'warn'); warned = true; return; }
      if(!el) return;
      el.innerHTML = '<div class="load-error"><span></span><button type="button" class="btn btn-secondary btn-sm">Retry</button></div>';
      el.querySelector('span').textContent = 'Could not load this. ' + (e.name === 'TimeoutError' ? 'The server took too long.' : e.message);
      el.querySelector('button').onclick = () => { el.innerHTML = skeleton(3); refresh(); };
    }
  };
  // One request at a time. A refresh asked for after an action starts after the running one,
  // which may still carry the old state.
  const refresh = () => {
    const mine = (running || Promise.resolve()).then(load);
    running = mine;
    return mine.finally(() => { if(running === mine) running = null; });
  };
  refresh.idle = () => running ? running : refresh();
  refresh();
  return refresh;
}
function skeleton(rows){
  return '<div class="skel-list" aria-hidden="true">' + '<div class="skel skel-row"></div>'.repeat(rows) + '</div>';
}
/* Run fn once, when el comes near the visible part of the page. */
function whenVisible(el, fn){
  if(!el || !('IntersectionObserver' in window)) return fn();
  const seen = new IntersectionObserver(items => {
    if(items.some(i => i.isIntersecting)){ seen.disconnect(); fn(); }
  }, {rootMargin: '300px'});
  seen.observe(el);
}

function autoRefresh(ms, fn){
  const run = fn || softRefresh;
  let timer = null;
  const tick = () => { if(document.visibilityState === 'visible') run(); };
  const start = () => { if(!timer) timer = setInterval(tick, ms); };
  const stop = () => { clearInterval(timer); timer = null; };
  document.addEventListener('visibilitychange', () => {
    if(document.visibilityState === 'visible'){ run(); start(); } else stop();
  });
  start();
  return stop;
}

/* Wait for an op-log stream (build/deploy/update) to finish. Resolves with the final
 * status. Survives dropped connections: it resumes where it left off while the
 * server still reports the operation as running. */
function watchOperation(pid, opKey, onLine){
  return new Promise(resolve => {
    let done = false, lastId = 0, failures = 0, es = null;
    const statusOf = async () => {
      try{ return (await (await fetch('/api/projects/'+pid+'/operations/'+opKey, {cache:'no-store'})).json()).status || 'unknown'; }
      catch(e){ return 'unknown'; }
    };
    const finish = async () => {
      if(done) return; done = true; if(es) es.close();
      resolve(await statusOf());
    };
    const open = () => {
      es = new EventSource('/api/projects/'+pid+'/op-log?op_key='+encodeURIComponent(opKey)+'&last_id='+lastId);
      es.onmessage = e => {
        const id = parseInt(e.lastEventId, 10);
        if(id > lastId) lastId = id;
        const d = JSON.parse(e.data);
        if(onLine && d.line) onLine(d.line, d.status);
        if(d.done) finish();
      };
      es.onerror = async () => {
        es.close();
        if(done) return;
        const st = await statusOf();
        if(st === 'running' || (st === 'unknown' && ++failures <= 20)) setTimeout(() => { if(!done) open(); }, 2000);
        else finish();
      };
    };
    open();
  });
}

/* ---------- Running work: always visible, with a Stop button ---------- */

const DLJobs = (() => {
  let jobs = [], bar = null, loading = null;

  function age(iso){
    const s = Math.max(0, Math.round((Date.now() - new Date(iso)) / 1000));
    return s < 60 ? s + 's' : Math.floor(s / 60) + 'm ' + (s % 60) + 's';
  }
  function draw(){
    if(!bar){
      bar = document.createElement('div'); bar.id = 'jobsBar'; bar.className = 'jobs-bar';
      bar.setAttribute('role', 'region'); bar.setAttribute('aria-label', 'Running now');
      bar.addEventListener('click', e => { const b = e.target.closest('[data-stop]'); if(b) ask(jobs.find(j => j.id === b.dataset.stop)); });
      document.body.appendChild(bar);
    }
    bar.hidden = !jobs.length;
    const h = escapeHtml;
    bar.innerHTML = jobs.map(j => `<div class="job-row"><span class="job-dot"></span>
      <div class="job-text"><strong>${h(j.what)}${j.project && !j.what.includes(j.project) ? ' of ' + h(j.project) : ''}</strong>
      <span>${j.stopping ? 'Stopping' + (j.waiting_for ? ': ' + h(j.waiting_for) + ' first' : '...') : 'Running for ' + age(j.started_at)}</span></div>
      ${j.project_id && location.pathname !== '/projects/' + j.project_id ? `<a class="btn btn-secondary btn-xs" href="/projects/${j.project_id}">Open</a>` : ''}
      ${j.stoppable ? `<button type="button" class="btn btn-danger btn-xs" data-stop="${h(j.id)}" ${j.stopping ? 'disabled' : ''}>Stop</button>` : ''}</div>`).join('');
  }
  function load(){
    return loading = loading || (async () => {
      try{
        const r = await fetch('/api/overview/jobs', {cache:'no-store'});
        if(r.ok && !r.redirected) jobs = (await r.json()).jobs;
      }catch(e){}
      loading = null;
      draw();
      document.dispatchEvent(new CustomEvent('dl:jobs', {detail: jobs}));
      return jobs;
    })();
  }
  /* Ask first, then stop. */
  function ask(job){
    if(!job) return showToast('This is not running any more', 'warn');
    showConfirmModal('Stop this?', job.what + (job.project ? ' of ' + job.project : '') + ' is running. ' + job.effect, 'Yes, stop it', 'btn-danger', async () => {
      const r = await fetch('/api/overview/jobs/' + encodeURIComponent(job.id) + '/stop', {method:'POST'});
      const d = await r.json().catch(() => ({}));
      if(r.ok) showToast('Stopping ' + job.what.toLowerCase() + '...', 'warn');
      else showToast(d.detail || 'Could not stop it', 'error');
      load();
    }, 'Keep it running');
  }
  /* The job of an operation key, or else of a project. */
  async function stop(opKey, pid){
    const now = await load();
    ask(now.find(j => opKey && j.op_key === opKey) || now.find(j => pid && j.project_id === pid));
  }
  if(location.pathname !== '/login') window.addEventListener('load', () => {
    load();
    autoRefresh(3000, load);
    // Work started from this page shows up at once.
    const plain = window.fetch;
    window.fetch = (url, o) => {
      const answer = plain(url, o);
      if(o && /^(POST|DELETE)$/i.test(o.method || '') && !/jobs|error-log/.test(String(url))) setTimeout(load, 400);
      return answer;
    };
  });
  return {load, ask, stop, all: () => jobs};
})();

/* ---------- DockLiner self update ---------- */

const DLUpdate = (() => {
  const CACHE_KEY = 'dl-update-check';
  const CACHE_MS = 30 * 60 * 1000;
  let last = null;

  function readCache(){
    try{
      const c = JSON.parse(localStorage.getItem(CACHE_KEY) || 'null');
      if(c && Date.now() - c.at < CACHE_MS) return c.data;
    }catch(e){}
    return null;
  }
  function writeCache(data){
    try{ localStorage.setItem(CACHE_KEY, JSON.stringify({at:Date.now(), data})); }catch(e){}
  }

  async function check(force){
    if(!force){ const c = readCache(); if(c){ last = c; markNav(c); return c; } }
    const r = await fetch('/api/system/update/check' + (force ? '?fetch=true' : ''), {cache:'no-store'});
    if(!r.ok) throw new Error('check failed');
    last = await r.json();
    writeCache(last);
    markNav(last);
    return last;
  }

  function markNav(info){
    const has = !!(info && info.update_available);
    document.querySelectorAll('[data-update-dot]').forEach(el => el.hidden = !has);
    ['updateChip', 'updateChipMobile'].forEach(id => {
      const chip = document.getElementById(id);
      if(!chip) return;
      chip.hidden = !has;
      const count = chip.querySelector('[data-count]');
      if(has && count) count.textContent = '(' + info.behind + ')';
    });
  }

  const $ = id => document.getElementById(id);

  function setStep(text, kind){
    const el = $('upd-step');
    if(el){ el.textContent = text; el.className = 'upd-step ' + (kind || ''); }
  }
  function renderLog(lines){
    const box = $('upd-log');
    if(!box) return;
    box.textContent = (lines || []).join('\n');
    box.hidden = !lines || !lines.length;
    box.scrollTop = box.scrollHeight;
  }

  function open(info){
    info = info || last;
    const m = $('update-modal');
    if(!m) return;
    const list = $('upd-commits');
    const meta = $('upd-meta');
    const warn = $('upd-warn');
    renderLog([]);
    $('upd-run').hidden = false;
    $('upd-run').disabled = false;
    $('upd-close').disabled = false;
    $('upd-progress').hidden = true;
    if(!info){ setStep('Checking for updates...'); }
    else if(info.git === false){
      setStep(info.message || 'Self update is unavailable.', 'error');
      $('upd-run').hidden = true;
    } else if(!info.update_available){
      setStep('DockLiner is up to date (' + (info.commit || '') + ').', 'ok');
      $('upd-run').hidden = true;
    } else {
      setStep(info.behind + ' new commit' + (info.behind === 1 ? '' : 's') + ' on ' + info.upstream);
    }
    if(meta) meta.textContent = info && info.git ? ('Current ' + (info.commit || '?') + (info.remote_commit ? ' → latest ' + info.remote_commit : '')) : '';
    if(list){
      list.innerHTML = (info && info.commits || []).map(c =>
        `<li><code>${escapeHtml(c.sha)}</code><span>${escapeHtml(c.subject)}</span><time>${escapeHtml(timeAgo(c.date))}</time></li>`
      ).join('');
      list.hidden = !(info && info.commits && info.commits.length);
    }
    if(warn){
      const notes = [];
      if(info && info.dirty_files && info.dirty_files.length) notes.push('Local edits to ' + info.dirty_files.length + ' file(s) are kept (your .env is always preserved).');
      if(info && info.requirements_changed) notes.push('New Python dependencies will be installed first.');
      if(info && info.fetch_error) notes.push('Could not reach the remote: ' + info.fetch_error);
      warn.innerHTML = notes.map(n => '<div>' + escapeHtml(n) + '</div>').join('');
      warn.hidden = !notes.length;
    }
    m.classList.add('active');
    m.style.display = 'flex';
  }

  function close(){
    const m = $('update-modal');
    if(!m || $('upd-close').disabled) return;
    m.classList.remove('active');
    m.style.display = 'none';
  }

  async function checkAndOpen(){
    open(null);
    try{ open(await check(true)); }
    catch(e){ setStep('Could not check for updates.', 'error'); }
  }

  const sleep = ms => new Promise(r => setTimeout(r, ms));

  // Resolves true once the server restarted (new boot_id). With watchUpdate, also
  // follows the update status so a failure after the hand-off is reported (it
  // resolves to {error, log}) instead of waiting for a restart that won't come.
  async function waitForRestart(oldBoot, timeoutMs, watchUpdate){
    const end = Date.now() + (timeoutMs || 180000);
    let sawDown = false;
    while(Date.now() < end){
      await sleep(1500);
      try{
        const r = await fetch('/api/ping', {cache:'no-store'});
        if(r.ok){
          const d = await r.json();
          if(d.boot_id && d.boot_id !== oldBoot) return true;
          if(watchUpdate){
            const st = await (await fetch('/api/system/update/status', {cache:'no-store'})).json();
            renderLog(st.log);
            if(st.state === 'error') return {error: st.error || 'Update failed', log: st.log};
          }
        } else sawDown = true;
      }catch(e){ sawDown = true; }
      setStep(sawDown ? 'Restarting DockLiner...' : 'Applying update...');
    }
    return false;
  }

  async function run(){
    try{ await follow(); } finally { $('upd-stop').hidden = true; }
  }
  async function follow(){
    const runBtn = $('upd-run'), closeBtn = $('upd-close');
    runBtn.disabled = true; closeBtn.disabled = true;
    $('upd-progress').hidden = false;
    $('upd-stop').hidden = false;
    setStep('Starting update...');
    let bootId = null;
    try{
      const r = await fetch('/api/system/update', {method:'POST'});
      const d = await r.json().catch(() => ({}));
      if(!r.ok) throw new Error(d.detail || 'Update could not start');
      bootId = d.boot_id;
    }catch(e){
      setStep(e.message, 'error'); runBtn.disabled = false; closeBtn.disabled = false; $('upd-progress').hidden = true; return;
    }

    // Follow progress until the old process hands off or fails.
    for(let i = 0; i < 600; i++){
      await sleep(1000);
      let st;
      try{ st = await (await fetch('/api/system/update/status', {cache:'no-store'})).json(); }
      catch(e){ break; }  // server went down: it is restarting
      renderLog(st.log);
      if(st.boot_id && st.boot_id !== bootId) break;
      if(st.state === 'error'){
        setStep(st.error || 'Update failed', 'error');
        $('upd-progress').hidden = true; closeBtn.disabled = false; runBtn.disabled = false;
        return;
      }
      if(st.state === 'done' && st.result === 'up_to_date'){
        setStep('Already up to date.', 'ok'); $('upd-progress').hidden = true; closeBtn.disabled = false; runBtn.hidden = true;
        return;
      }
      if(st.state === 'restarting' || st.state === 'applied'){ $('upd-stop').hidden = true; setStep('Applying update...'); break; }
      setStep((st.log && st.log.length ? st.log[st.log.length-1].replace(/^\S+\s/, '') : 'Working...'));
    }

    const ok = await waitForRestart(bootId, 180000, true);
    if(ok && ok.error){
      setStep(ok.error, 'error');
      $('upd-progress').hidden = true; closeBtn.disabled = false; runBtn.disabled = false;
      return;
    }
    if(ok){
      try{  // it answers again, but maybe because it went back to the previous version
        const st = await (await fetch('/api/system/update/status', {cache:'no-store'})).json();
        if(st.state === 'error'){
          renderLog(st.log);
          setStep(st.error || 'Update failed', 'error');
          $('upd-progress').hidden = true; closeBtn.disabled = false;
          return;
        }
      }catch(e){}
    }
    if(!ok){
      setStep('DockLiner did not come back within 3 minutes. Check the server logs.', 'error');
      $('upd-progress').hidden = true; closeBtn.disabled = false;
      return;
    }
    try{
      const st = await (await fetch('/api/system/update/status', {cache:'no-store'})).json();
      renderLog(st.log);
    }catch(e){}
    try{ localStorage.removeItem(CACHE_KEY); }catch(e){}
    setStep('Updated. Loading the new version...', 'ok');
    await sleep(600);
    location.reload();
  }

  /* Restart without updating (used by Settings). */
  async function restart(){
    let boot = null;
    try{ boot = (await (await fetch('/api/ping', {cache:'no-store'})).json()).boot_id; }catch(e){}
    const r = await fetch('/api/system/restart', {method:'POST'});
    if(!r.ok){ const d = await r.json().catch(()=>({})); showToast(d.detail || 'Restart failed', 'error'); return; }
    showToast('Restarting DockLiner...', 'success');
    if(await waitForRestart(boot, 90000)) location.reload();
    else showToast('Server has not come back yet', 'error');
  }

  return { check, open: checkAndOpen, close, run, restart, markNav, waitForRestart };
})();

// Background check once per page load (cached for 30 min). Skipped on login.
if(location.pathname !== '/login'){
  window.addEventListener('load', () => { setTimeout(() => DLUpdate.check(false).catch(() => {}), 1500); });
}

// Error reporter: only on authenticated pages (skip login page)
(function initErrorReporter(){
  const path = location.pathname;
  if(path === '/login' || path.startsWith('/static/')) return;
  if(!window.__errorReporterInstalled){
    window.__errorReporterInstalled = true;
    window.addEventListener('error', function(e){
      reportJsError(e.message || 'Uncaught error', e.error && e.error.stack ? e.error.stack : e.filename + ':' + e.lineno, 'error');
    });
    window.addEventListener('unhandledrejection', function(e){
      let msg = 'Unhandled promise rejection';
      let stack = '';
      if(e.reason){
        msg = e.reason.message || String(e.reason);
        stack = e.reason.stack || String(e.reason);
      }
      reportJsError(msg, stack, 'error');
    });
  }
})();

function reportJsError(message, stack, level){
  try{
    const payload = {
      message: String(message).slice(0,1000),
      stack: String(stack || '').slice(0,4000),
      url: location.href,
      level: level || 'error'
    };
    navigator.sendBeacon('/api/error-log', new Blob([JSON.stringify(payload)], {type:'application/json'}));
  }catch(e){ /* silent */ }
}
