/* Helpers of the Docker, Monitor, Files and Database pages. */
async function callApi(url, body, method){
  const r = await fetch(url, body === undefined && !method ? {cache: 'no-store'} :
    {method: method || 'POST', headers: body instanceof FormData ? {} : {'Content-Type': 'application/json'}, body: body instanceof FormData ? body : JSON.stringify(body || {})});
  if(r.redirected && r.url.endsWith('/login')){ location.href = '/login'; throw new Error('Log in again'); }
  const d = await r.json().catch(() => ({}));
  if(!r.ok){
    const e = new Error(typeof d.detail === 'string' ? d.detail : Array.isArray(d.detail) ? d.detail.map(x => (x.loc || []).slice(-1) + ': ' + x.msg).join('. ') : 'The server answered ' + r.status);
    e.status = r.status;
    throw e;
  }
  return d;
}
/* Run something for a button; a failure is shown to the user. Resolves to undefined then. */
const attempt = (btn, fn) => withBusy(btn, async () => { try{ return await fn(); }catch(e){ showToast(e.message, 'error'); } });
const sized = v => {
  if(v === null || v === undefined) return '-';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let i = 0;
  while(v >= 1024 && i < 4){ v /= 1024; i++; }
  return (v >= 100 || i === 0 ? Math.round(v) : v.toFixed(1)) + ' ' + units[i];
};
const icon = name => `<span class="material-symbols-outlined" aria-hidden="true">${name}</span>`;
const moment = ts => new Date(ts * 1000).toLocaleString(undefined, {day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit'});
const lasting = s => s < 60 ? Math.round(s) + ' s' : s < 3600 ? Math.round(s / 60) + ' min' : s < 172800 ? Math.round(s / 3600) + ' h' : Math.round(s / 86400) + ' days';

/* A dialog on top of the page; an element with [data-close] closes it. */
function openDialog(title, html, {small = false, footer = '', onclose} = {}){
  const d = document.createElement('div');
  d.className = 'dialog' + (small ? ' small' : '');
  d.innerHTML = `<div role="dialog" aria-modal="true"><header><h3></h3><button type="button" class="icon-btn" data-close aria-label="Close">${icon('close')}</button></header><div class="dialog-body">${html}</div>${footer ? `<footer>${footer}</footer>` : ''}</div>`;
  d.querySelector('h3').textContent = title;
  const before = document.activeElement;
  const close = () => {
    if(d.canClose && !d.canClose()) return;
    document.removeEventListener('keydown', keys);
    d.remove();
    if(before && before.isConnected) before.focus();
    if(onclose) onclose();
  };
  const keys = e => {
    const asking = document.getElementById('confirm-modal');
    if(e.key === 'Escape' && d === [...document.querySelectorAll('.dialog')].pop() && asking.style.display !== 'flex') close();
  };
  document.addEventListener('keydown', keys);
  d.addEventListener('click', e => { if(e.target === d || e.target.closest('[data-close]')) close(); });
  document.body.append(d);
  (d.querySelector('input,textarea') || d.querySelector('[data-close]')).focus();
  d.close = close;
  d.body = d.querySelector('.dialog-body');
  return d;
}
/* Ask for one line of text; resolves to it, or null. */
function askText(title, label, value, ok){
  return new Promise(resolve => {
    let answer = null;
    const d = openDialog(title, `<form id="askForm"><label class="field"><span></span><input class="input" autocomplete="off" spellcheck="false"></label></form>`,
      {small: true, footer: `<button type="button" class="btn btn-secondary" data-close>Cancel</button><button class="btn btn-primary" form="askForm">${escapeHtml(ok || 'Save')}</button>`, onclose: () => resolve(answer)});
    d.querySelector('.field span').textContent = label;
    const input = d.querySelector('input');
    input.value = value || '';
    const dot = input.value.lastIndexOf('.');
    input.setSelectionRange(0, dot > 0 && !/[\\/]/.test(input.value) ? dot : input.value.length);
    d.querySelector('form').onsubmit = e => { e.preventDefault(); if(input.value.trim()){ answer = input.value.trim(); d.close(); } };
  });
}
/* Ports as people think of them: what the server listens on, and what it leads to inside. */
function portChips(ports){
  return ports.map(p => {
    const udp = p.proto === 'tcp' ? '' : ' ' + escapeHtml(p.proto);
    if(!p.host) return `<span class="port inner" title="Only other containers can reach port ${p.container}">${icon('lock')}${p.container}${udp}</span>`;
    return `<span class="port" title="${p.local ? 'Only this server itself' : 'Everyone'} can reach port ${p.host}. It leads to port ${p.container} in the container.">${icon(p.local ? 'home' : 'public')}<b>${p.host}</b>${p.host === p.container ? '' : `→ ${p.container}`}${udp}</span>`;
  }).join('');
}

/* Do something that needs the DockLiner password again. The dialog stays open until it worked or was closed. */
function withPassword(title, text, ok, fn, {danger = false} = {}){
  const d = openDialog(title, `<form id="pwAsk"><p class="hint"></p><input type="text" name="username" autocomplete="username" hidden><label class="field"><span>Your DockLiner password</span><input class="input" type="password" autocomplete="current-password" required></label><p class="hint" role="alert" style="color:var(--error);margin:10px 0 0" hidden></p></form>`,
    {small: true, footer: `<button type="button" class="btn btn-secondary" data-close>Cancel</button><button class="btn ${danger ? 'btn-end' : 'btn-primary'}" form="pwAsk"></button>`});
  const [note, wrong] = d.querySelectorAll('.hint'), input = d.querySelector('[type=password]'), go = d.querySelector('footer .btn:last-child');
  note.textContent = text; go.textContent = ok; input.focus();
  d.querySelector('form').onsubmit = e => { e.preventDefault(); withBusy(go, async () => {
    wrong.hidden = true;
    try{ await fn(input.value); d.close(); }catch(x){ wrong.textContent = x.message; wrong.hidden = false; input.select(); }
  }); };
}
/* Hand a click or Enter on a row to fn(row). */
const rowClicks = (table, fn) => { const go = e => { const r = e.target.closest('tr.go'); if(r && !e.target.closest('button,a')){ e.preventDefault(); fn(r); } }; table.addEventListener('click', go); table.addEventListener('keydown', e => { if(e.key === 'Enter') go(e); }); };
const pct = v => v === null || v === undefined ? '-' : (v >= 10 ? v.toFixed(0) : v.toFixed(1)) + '%';
const perSec = v => v ? sized(v) + '/s' : '-';
const meter = (v, limit = 90) => `<span class="mini"><i class="${v >= limit ? 'bad' : ''}" style="width:${Math.min(100, v)}%"></i></span>`;
const fact = (name, value, note, m) => `<div class="fact"><small>${name}</small><b>${value}</b><span>${note}</span>${m === undefined || m === null ? '' : meter(m)}</div>`;
