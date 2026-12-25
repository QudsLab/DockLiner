/* The staged menu on phones, light and dark, log out, and the number of new alerts. */
(() => {
  const pop = document.getElementById('nbPop'), scrim = document.getElementById('nbScrim'), menu = document.getElementById('nbMenu');
  if(!pop) return;
  const show = on => {
    pop.hidden = scrim.hidden = !on;
    menu.setAttribute('aria-expanded', on);
    document.body.style.overflow = on ? 'hidden' : '';
    if(on){
      const open = pop.querySelector('.nb-sec.open');
      if(open) pop.scrollTop = Math.max(0, open.offsetTop - 60);
    }
  };
  menu.onclick = () => show(pop.hidden);
  scrim.onclick = () => show(false);
  document.addEventListener('keydown', e => { if(e.key === 'Escape' && !pop.hidden){ show(false); menu.focus(); } });
  window.addEventListener('pageshow', () => show(false));  // also when the browser goes back to this page
  pop.addEventListener('click', e => {
    const row = e.target.closest('.nb-row');
    if(!row) return;
    const sec = row.parentElement, on = !sec.classList.contains('open');
    pop.querySelectorAll('.nb-sec').forEach(s => {  // one section at a time
      s.classList.toggle('open', s === sec && on);
      s.querySelector('.nb-row').setAttribute('aria-expanded', s === sec && on);
    });
  });
  document.querySelectorAll('[data-theme-toggle]').forEach(b => b.onclick = () => {
    const html = document.documentElement;
    html.dataset.theme = html.dataset.theme === 'light' ? 'dark' : 'light';
    setCookie('dockliner-theme', html.dataset.theme);
    applyGlobalAppearance();
  });
  document.querySelectorAll('[data-logout]').forEach(b => b.onclick = () => {
    show(false);
    showConfirmModal('Log out?', 'You will be signed out of DockLiner on this device.', 'Log out', 'btn-primary', async () => {
      await fetch('/api/logout', {method: 'POST'});
      location.href = '/login';
    });
  });
  const count = async () => {
    try{
      const r = await fetch('/api/server/alerts/count', {cache: 'no-store'});
      if(!r.ok || r.redirected) return;
      const n = (await r.json()).unseen;
      document.querySelectorAll('[data-alert-count]').forEach(b => { b.hidden = !n; b.textContent = n > 99 ? '99+' : n; });
      if(navigator.setAppBadge) n ? navigator.setAppBadge(n) : navigator.clearAppBadge();
    }catch(e){}
  };
  document.addEventListener('dl:alerts', count);
  window.addEventListener('load', () => { count(); autoRefresh(60000, count); });
})();
