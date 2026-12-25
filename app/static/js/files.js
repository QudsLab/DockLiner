/* The file manager of the whole server (administrator only). */
(() => {
  const API = '/api/server/files', $ = id => document.getElementById(id), h = escapeHtml, list = $('list');
  let here = null, turn = 0;
  const join = name => here.path.endsWith(here.sep) ? here.path + name : here.path + here.sep + name;
  const post = (what, body) => callApi(`${API}/${what}`, body);

  async function go(path, remember = true){
    const mine = ++turn;
    if(!here) list.innerHTML = '<div style="padding:14px">' + skeleton(5) + '</div>';
    try{
      const d = await callApi(API + '?path=' + encodeURIComponent(path || ''));
      if(mine !== turn) return;
      here = d;
      if(remember && location.hash !== '#' + encodeURIComponent(d.path)) history.pushState(null, '', '#' + encodeURIComponent(d.path));
      $('find').value = '';
      draw();
    }catch(e){
      if(mine !== turn) return;
      if(here) return showToast(e.message, 'error');
      if(path) return go('', false);
      list.innerHTML = `<div class="none">${h(e.message)}</div>`;
      document.querySelectorAll('.bar').forEach(b => { b.hidden = true; b.style.display = 'none'; });
    }
  }
  const again = () => go(here.path, false);

  function crumbs(){
    const parts = here.path.split(here.sep).filter(Boolean), root = here.sep === '/' ? '/' : '';
    let at = root;
    $('crumbs').innerHTML = (root ? '<button type="button" data-go="/">/</button>' : '') + parts.map((p, i) => {
      at = i || !root ? (at ? at.replace(/[\\/]$/, '') + here.sep : '') + p : root + p;
      return `<button type="button" data-go="${h(at + (/^[A-Za-z]:$/.test(at) ? here.sep : ''))}">${h(p)}</button>`;
    }).join(`<span class="dim">${h(here.sep)}</span>`) + `<button type="button" id="typePath" title="Type a path" aria-label="Type a path" style="margin-left:auto">${icon('edit')}</button>`;
    $('typePath').onclick = () => {
      $('crumbs').innerHTML = '<form><input aria-label="Path" spellcheck="false" autocapitalize="off"></form>';
      const input = $('crumbs').querySelector('input');
      input.value = here.path; input.focus(); input.select();
      $('crumbs').querySelector('form').onsubmit = e => { e.preventDefault(); go(input.value.trim()); };
      input.onkeydown = e => { if(e.key === 'Escape') crumbs(); };
      input.onblur = () => setTimeout(crumbs, 150);
    };
  }
  function draw(){
    crumbs();
    $('up').disabled = !here.parent;
    $('places').innerHTML = here.places.map(p => `<button type="button" data-go="${h(p.path)}">${h(p.name)}</button>`).join('');
    const q = $('find').value.trim().toLowerCase(), items = here.items.filter(i => !q || i.name.toLowerCase().includes(q));
    list.innerHTML = '<div class="file head"><span></span><span>Name</span><span class="num">Size</span><span class="wide">Changed</span><span class="wide">Mode</span><span class="wide">Owner</span><span></span></div>' + items.map(i => {
      const n = here.items.indexOf(i);
      return `<div class="file ${i.kind}" data-n="${n}">${icon(i.link ? 'link' : i.kind === 'dir' ? 'folder' : i.kind === 'file' ? 'draft' : 'help')}<button type="button" class="name" title="${h(i.name)}${i.link ? ' → ' + h(i.link) : ''}">${h(i.name)}</button><span class="dim num">${i.kind === 'dir' ? '' : sized(i.size)}</span><span class="dim wide">${moment(i.changed)}</span><span class="dim wide">${h(i.mode)}</span><span class="dim wide">${h(i.owner)}</span><button type="button" class="icon-btn" data-menu aria-label="Actions for ${h(i.name)}">${icon('more_vert')}</button></div>`;
    }).join('') + (items.length ? '' : `<div class="none">${q ? 'Nothing matches.' : 'This folder is empty.'}</div>`);
    $('foot').textContent = `${here.items.length} items${here.more ? ' shown, ' + here.more + ' more not shown' : ''}. ${sized(here.free)} free of ${sized(here.total)} on this disk.`;
  }

  /* ---------- one file ---------- */
  async function edit(path, name){
    let f;
    try{ f = await callApi(`${API}/read?path=${encodeURIComponent(path)}`); }catch(e){ return showToast(e.message, 'error'); }
    const get = `<a class="btn btn-secondary" href="${API}/download?path=${encodeURIComponent(path)}" download>Download</a>`;
    if(f.binary) return openDialog(name, `<div class="none">This file is not text (${sized(f.size)}).</div>`, {small: true, footer: get});
    const d = openDialog(f.path, (f.readonly ? `<p class="hint">${h(f.readonly)}</p>` : '') + '<textarea class="input edit" spellcheck="false" autocapitalize="off" aria-label="Contents"></textarea>',
      {footer: get + (f.readonly ? '' : '<button type="button" class="btn btn-primary" data-save>Save</button>')});
    const box = d.querySelector('textarea'), crlf = /\r\n/.test(f.text);
    box.value = f.text;
    box.readOnly = !!f.readonly;
    box.setSelectionRange(0, 0); box.scrollTop = 0;
    let saved = box.value, version = f.version;
    d.canClose = () => {
      if(box.value === saved) return true;
      showConfirmModal('Close without saving?', 'Your changes to this file are lost.', 'Close it', 'btn-danger', () => { saved = box.value; d.close(); }, 'Go on editing');
      return false;
    };
    const btn = d.querySelector('[data-save]'), save = () => attempt(btn, async () => {
      const text = box.value;  // a text box turns every line end into \n
      const r = await post('write', {path: f.path, text: crlf ? text.replace(/\r?\n/g, '\r\n') : text, version});
      version = r.result.version; saved = text;
      showToast('Saved ' + name);
      again();
    });
    if(btn) btn.onclick = save;
    box.onkeydown = e => {
      if((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's'){ e.preventDefault(); if(btn) save(); }
      if(e.key === 'Tab' && !e.shiftKey && btn){ e.preventDefault(); box.setRangeText('\t', box.selectionStart, box.selectionEnd, 'end'); }
    };
  }

  /* ---------- actions ---------- */
  const ACTIONS = {
    open: ['folder_open', 'Open', i => go(i.path)],
    edit: ['edit', 'Open and edit', i => edit(i.path, i.name)],
    download: ['download', 'Download', i => { location.href = `${API}/download?path=${encodeURIComponent(i.path)}`; }],
    rename: ['drive_file_rename_outline', 'Rename', async i => { const to = await askText('Rename', 'New name', i.name, 'Rename'); if(to && to !== i.name) run(() => post('rename', {path: i.path, to})); }],
    move: ['drive_file_move', 'Move to...', async i => { const to = await askText('Move ' + i.name, 'To this folder (full path)', here.path, 'Move'); if(to && to !== here.path) run(() => post('rename', {path: i.path, to}), 'Moved'); }],
    copy: ['content_copy', 'Copy to...', async i => { const to = await askText('Copy ' + i.name, 'To this folder (full path)', here.path, 'Copy'); if(to) run(() => post('copy', {path: i.path, to}), 'Copied'); }],
    path: ['link', 'Copy the path', i => navigator.clipboard ? navigator.clipboard.writeText(i.path).then(() => showToast('Path copied')) : showInfoModal('Path', i.path)],
    size: ['data_usage', 'Size of the folder', async i => run(async () => { const r = await callApi(`${API}/size?path=${encodeURIComponent(i.path)}`); showInfoModal(i.name, `${r.complete ? '' : 'More than '}${sized(r.size)} in ${r.files.toLocaleString()} files`); }, '', false)],
    mode: ['lock', 'Permissions', async i => { const to = await askText('Permissions of ' + i.name, 'Numbers such as 644 (files) or 755 (folders and programs)', i.mode, 'Change'); if(to) run(() => post('chmod', {path: i.path, to}), 'Changed'); }],
    remove: ['delete', 'Delete', i => showConfirmModal('Delete ' + i.name + '?', 'It goes to the trash, where you can take it back. Whatever uses it now may stop working.', 'Delete', 'btn-danger', () => run(async () => {
      try{ await post('delete', {path: i.path}); }catch(e){
        if(e.status !== 409) throw e;
        return setTimeout(() => showConfirmModal('Delete ' + i.name + ' for good?', e.message + ' This cannot be undone.', 'Delete for good', 'btn-danger', () => run(() => post('delete', {path: i.path, forever: true}), 'Deleted')), 200);
      }
      showToast(i.name + ' is in the trash');
    }))],
  };
  async function run(fn, done, refresh = true){
    try{ await fn(); if(done) showToast(done); }catch(e){ showToast(e.message, 'error'); }
    if(refresh) again();
  }
  let menu = null;
  const closeMenu = () => { if(menu){ menu.remove(); menu = null; } };
  function openMenu(i, x, y){
    closeMenu();
    const unix = here.sep === '/', names = [i.kind === 'dir' ? 'open' : i.kind === 'file' ? 'edit' : '', i.kind === 'other' ? '' : 'download', 'rename', 'move', 'copy', 'path', i.kind === 'dir' ? 'size' : '', unix && !i.link ? 'mode' : '', 'remove'].filter(Boolean);
    menu = document.createElement('div');
    menu.className = 'menu'; menu.setAttribute('role', 'menu');
    menu.innerHTML = names.map(n => `<button type="button" role="menuitem" data-do="${n}"${n === 'remove' ? ' class="bad"' : ''}>${icon(ACTIONS[n][0])}${ACTIONS[n][1]}</button>`).join('');
    document.body.append(menu);
    menu.style.left = Math.max(8, Math.min(x, innerWidth - menu.offsetWidth - 8)) + 'px';
    menu.style.top = Math.max(8, Math.min(y, innerHeight - menu.offsetHeight - 8)) + 'px';
    menu.onclick = e => { const b = e.target.closest('[data-do]'); if(b){ closeMenu(); ACTIONS[b.dataset.do][2](i); } };
    menu.querySelector('button').focus({focusVisible: false});
  }
  document.addEventListener('pointerdown', e => { if(menu && !menu.contains(e.target)) closeMenu(); });
  document.addEventListener('keydown', e => { if(e.key === 'Escape') closeMenu(); });
  window.addEventListener('scroll', closeMenu, {passive: true});

  const item = e => { const row = e.target.closest('[data-n]'); return row && here.items[row.dataset.n]; };
  list.onclick = e => {
    const i = item(e);
    if(!i) return;
    const m = e.target.closest('[data-menu]');
    if(m){ const r = m.getBoundingClientRect(); return openMenu(i, r.right - 200, r.bottom + 4); }
    if(e.target.closest('.name')) i.kind === 'dir' ? go(i.path) : i.kind === 'file' ? edit(i.path, i.name) : showToast('This is not a normal file', 'warn');
  };
  list.oncontextmenu = e => { const i = item(e); if(i){ e.preventDefault(); openMenu(i, e.clientX, e.clientY); } };
  document.addEventListener('click', e => { const b = e.target.closest('[data-go]'); if(b) go(b.dataset.go); });
  $('up').onclick = () => { if(here && here.parent) go(here.parent); };
  $('find').oninput = draw;
  $('newFolder').onclick = async () => { const to = await askText('New folder', 'Name', '', 'Create'); if(to) run(() => post('folder', {path: here.path, to})); };
  $('newFile').onclick = async () => {
    const name = await askText('New file', 'Name', '', 'Create');
    if(!name) return;
    if(/[\\/]/.test(name)) return showToast('This name can\'t be used', 'error');
    const path = join(name);
    try{ await post('write', {path, new: true}); }catch(e){ return showToast(e.message, 'error'); }
    await again();
    edit(path, name);
  };

  /* ---------- upload ---------- */
  const send = (files, replace) => new Promise((resolve, reject) => {
    const body = new FormData(), x = new XMLHttpRequest();
    body.append('folder', here.path); body.append('replace', replace);
    files.forEach(f => body.append('files', f));
    x.open('POST', API + '/upload');
    x.upload.onprogress = e => { $('uploadBtn').textContent = e.loaded < e.total ? Math.round(e.loaded / e.total * 100) + '%' : 'Saving'; };
    x.onload = () => {
      let d = {};
      try{ d = JSON.parse(x.responseText); }catch(e){}
      if(x.status < 300) return resolve(d);
      const err = new Error(typeof d.detail === 'string' ? d.detail : x.status === 413 ? 'This file is too big for the proxy in front of DockLiner' : 'The upload failed (' + x.status + ')');
      err.status = x.status; reject(err);
    };
    x.onerror = () => reject(new Error('The connection broke during the upload'));
    x.send(body);
  });
  async function upload(files){
    files = [...files];
    if(!files.length || !here) return;
    const there = files.filter(f => here.items.some(i => i.name === f.name)).map(f => f.name);
    const start = replace => withBusy($('uploadBtn'), async () => {
      try{ await send(files, replace); showToast(files.length === 1 ? files[0].name + ' uploaded' : files.length + ' files uploaded'); }catch(e){ showToast(e.message, 'error'); }
      $('uploadBtn').textContent = 'Upload';
      again();
    });
    if(there.length) showConfirmModal('Replace ' + (there.length === 1 ? there[0] : there.length + ' files') + '?', 'The files on the server with the same name are overwritten.', 'Replace', 'btn-danger', () => start(true));
    else start(false);
  }
  $('uploadBtn').onclick = () => $('upload').click();
  $('upload').onchange = e => { upload(e.target.files); e.target.value = ''; };
  list.ondragover = e => { if([...e.dataTransfer.types].includes('Files')){ e.preventDefault(); list.classList.add('drop'); } };
  list.ondragleave = e => { if(!list.contains(e.relatedTarget)) list.classList.remove('drop'); };
  list.ondrop = e => { e.preventDefault(); list.classList.remove('drop'); upload(e.dataTransfer.files); };

  /* ---------- trash ---------- */
  $('trashBtn').onclick = () => {
    const d = openDialog('Trash', skeleton(3));
    const fill = async () => {
      const {items} = await callApi(API + '/trash');
      d.body.innerHTML = items.map(i => `<div class="file" style="grid-template-columns:24px minmax(0,1fr) auto auto">${icon(i.dir ? 'folder' : 'draft')}<span style="overflow-wrap:anywhere;padding:8px 0">${h(i.from)}<br><small class="dim">${moment(i.at)}</small></span><button type="button" class="btn btn-secondary btn-sm" data-back="${h(i.id)}">Put back</button><button type="button" class="icon-btn" data-erase="${h(i.id)}" aria-label="Delete for good" title="Delete for good">${icon('delete_forever')}</button></div>`).join('') || '<div class="none">The trash is empty.</div>';
    };
    fill().catch(e => { d.body.textContent = e.message; });
    d.body.onclick = e => {
      const back = e.target.closest('[data-back]'), erase = e.target.closest('[data-erase]');
      if(back) attempt(back, async () => { await post('trash/restore', {path: back.dataset.back}); showToast('Put back'); await fill(); again(); });
      if(erase) showConfirmModal('Delete for good?', 'This cannot be undone.', 'Delete', 'btn-danger', () => attempt(erase, async () => { await post('trash/erase', {path: erase.dataset.erase}); await fill(); }));
    };
  };
  const fromHash = () => { try{ return decodeURIComponent(location.hash.slice(1)); }catch(e){ return ''; } };
  window.addEventListener('popstate', () => go(fromHash(), false));
  go(fromHash(), false);
})();
