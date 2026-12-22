'use strict';

const $ = (s) => document.querySelector(s);
const $$ = (s) => [...document.querySelectorAll(s)];
let S = null;              // latest state from the server
let A = null;              // the account currently selected in the sidebar
let clockOffset = 0;       // server time - local time
let selId = localStorage.getItem('idler.selected') || '';
let view = 'dash';         // 'dash' | 'redeem' | 'login'
let loginTab = 'password'; // 'password' | 'qr'
let seenAddSeq = null;
let redeemTarget = '';
const sigs = {};           // last rendered signatures, to avoid needless DOM rebuilds

// Persona groups -> dot color class.
const PERSONA_ORDER = [1, 3, 2, 4, 6, 5, 7, 0];
const personaClass = (p) => ({ 3: 'p-away', 4: 'p-away', 2: 'p-busy', 5: 'p-look', 6: 'p-look', 7: 'p-off', 0: 'p-off' }[p] || '');

// ------------------------------------------------------------------ helpers

const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const now = () => Date.now() + clockOffset;
const art = (id) => `https://cdn.cloudflare.steamstatic.com/steam/apps/${id}/header.jpg`;
const plural = (n, w) => `${n} ${w}${n === 1 ? '' : 's'}`;
const acctName = (a) => a.auth.name || a.auth.accountName || 'Steam account';
const changedSig = (key, value) => {
  const sig = JSON.stringify(value);
  if (sigs[key] === sig) return false;
  sigs[key] = sig;
  return true;
};

function dur(ms, short = false) {
  ms = Math.max(0, ms);
  const s = Math.floor(ms / 1000);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  if (short) return h ? `${h}h ${m}m` : m ? `${m}m` : `${sec}s`;
  if (h) return `${h}:${String(m).padStart(2, '0')}:${String(sec).padStart(2, '0')}`;
  return `${m}:${String(sec).padStart(2, '0')}`;
}

function ago(t) {
  const m = Math.round((now() - t) / 60000);
  return m < 1 ? 'just now' : `${dur(m * 60000, true)} ago`;
}

// Talks to the Rust side of the app. `path` names the action.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

async function api(path, body = {}) {
  try {
    return await invoke('action', { path, body });
  } catch (e) {
    throw new Error(typeof e === 'string' ? e : (e && e.message) || 'Something went wrong.');
  }
}

async function act(path, body, okMsg) {
  try {
    await api(path, body);
    if (okMsg) toast(okMsg, 'ok');
    return true;
  } catch (e) {
    toast(e.message, 'error');
    return false;
  }
}

// Same as act(), for the selected account.
const aact = (path, body = {}, okMsg) => act(path, { ...body, account: A && A.id }, okMsg);

function toast(msg, kind = '') {
  const el = document.createElement('div');
  el.className = `toast ${kind}`;
  el.textContent = msg;
  $('#toasts').append(el);
  setTimeout(() => { el.style.transition = 'opacity .3s'; el.style.opacity = '0'; }, 3500);
  setTimeout(() => el.remove(), 3900);
}

function confirmBox(title, text, yes = 'Continue') {
  return new Promise((resolve) => {
    $('#modal-title').textContent = title;
    $('#modal-text').textContent = text;
    $('#modal-yes').textContent = yes;
    $('#modal').hidden = false;
    const done = (v) => { $('#modal').hidden = true; $('#modal-yes').onclick = $('#modal-no').onclick = null; resolve(v); };
    $('#modal-yes').onclick = () => done(true);
    $('#modal-no').onclick = () => done(false);
  });
}

function imgTag(id) {
  return `<img src="${art(id)}" alt="" loading="lazy" data-err="hide">`;
}

function avatarHtml(a, dot = false) {
  const style = a.auth.avatar ? ` style="background-image:url('${esc(a.auth.avatar)}')"` : '';
  const letter = a.auth.avatar ? '' : esc(acctName(a)[0].toUpperCase());
  return `<span class="avatar"${style}>${letter}${dot ? '<i></i>' : ''}</span>`;
}

// One-line status for an account, plus a CSS class for its color.
function accountStatus(a) {
  const st = a.auth.status;
  if (st === 'loggedOut') return ['out', 'Signed out'];
  if (st === 'loggingIn') return ['warn', 'Signing in…'];
  if (st === 'reconnecting') return ['warn', 'Reconnecting…'];
  if (a.running && a.paused) return ['warn', a.resumeAt ? 'Resuming soon…' : 'Paused: in a game'];
  if (a.running && a.scanning && !a.active.length) return ['run', 'Scanning badges…'];
  if (a.running) return ['run', `${a.mode === 'farm' ? 'Farming' : 'Idling'} · ${plural(a.active.length, 'game')}`];
  if (a.redeem && a.redeem.running) return ['run', 'Redeeming keys…'];
  return ['', `Ready · ${S.personaNames[a.persona]}`];
}

// ------------------------------------------------------------------ connect

function applyState(next) {
  S = next;
  clockOffset = S.now - Date.now();
  render();
}

async function connect() {
  await listen('state', (e) => applyState(e.payload));
  applyState(await invoke('state'));
}

// ------------------------------------------------------------------- render

function render() {
  // A sign-in just finished: jump to that account.
  if (seenAddSeq === null) seenAddSeq = S.lastAdded.seq;
  if (S.lastAdded.seq > seenAddSeq) {
    seenAddSeq = S.lastAdded.seq;
    selId = S.lastAdded.id;
    if (view === 'login') view = 'dash';
    $('#login-pass').value = '';
  }

  const accts = S.accounts;
  A = accts.find((a) => a.id === selId) || accts[0] || null;
  if (A) { selId = A.id; localStorage.setItem('idler.selected', selId); }

  renderTitleStatus();
  if (!accts.length) {
    document.body.classList.remove('has-sidebar');
    $('#app-view').hidden = true;
    $('#login-view').hidden = false;
    $('#login-slot-full').append($('#login-card'));
    renderLogin();
    return;
  }

  $('#login-view').hidden = true;
  $('#app-view').hidden = false;
  document.body.classList.add('has-sidebar');
  renderSidebar();

  $('#dash-view').hidden = view !== 'dash';
  $('#redeem-view').hidden = view !== 'redeem';
  $('#login-slot-main').hidden = view !== 'login';
  if (view === 'login') {
    $('#login-slot-main').append($('#login-card'));
    renderLogin();
  } else if (view === 'redeem') {
    renderRedeem();
  } else {
    renderDash();
  }
  tick();
}

// "Idling 12 games" in the title bar, across every account.
function renderTitleStatus() {
  const running = S.accounts.filter((a) => a.running);
  const el = $('#tb-status');
  el.hidden = !running.length;
  if (!running.length) return;
  const live = running.filter((a) => !a.paused);
  const games = live.reduce((n, a) => n + a.active.length, 0);
  el.classList.toggle('paused', !live.length);
  const who = running.length > 1 ? ` · ${plural(running.length, 'account')}` : '';
  el.lastElementChild.textContent = live.length
    ? `${running.some((a) => a.mode === 'farm') ? 'Farming' : 'Idling'} ${plural(games, 'game')}${who}`
    : `${running.some((a) => a.resumeAt) ? 'Resuming soon' : 'Paused: you\'re in a game'}${who}`;
}

function renderSidebar() {
  if (changedSig('acctList', [selId, view, S.accounts.map((a) => [a.id, accountStatus(a), a.auth.avatar, acctName(a)])])) {
    $('#acct-list').innerHTML = S.accounts.map((a) => {
      const [cls, text] = accountStatus(a);
      const active = a.id === selId && view !== 'login';
      return `<li><button class="acct-item ${cls} ${active ? 'active' : ''}" data-id="${a.id}">
        ${avatarHtml(a, true)}
        <span class="meta"><b>${esc(acctName(a))}</b><small>${esc(text)}</small></span>
      </button></li>`;
    }).join('');
  }
  $('#add-acct-btn').classList.toggle('active', view === 'login');

  const anyRunning = S.accounts.some((a) => a.running);
  const allBtn = $('#all-btn');
  allBtn.textContent = anyRunning ? 'Stop all' : 'Start all';
  allBtn.hidden = S.accounts.length < 2;
  allBtn.disabled = !anyRunning && !S.accounts.some((a) => a.auth.status === 'loggedIn');

  $$('.mode[data-mode]').forEach((b) => b.classList.toggle('active', view === 'dash' && b.dataset.mode === A.mode));
  $$('.mode[data-view]').forEach((b) => b.classList.toggle('active', view === b.dataset.view));

  // Selected account card + online status
  $('#acct-name').textContent = acctName(A);
  const av = $('#avatar');
  if (A.auth.avatar) { av.style.backgroundImage = `url("${A.auth.avatar}")`; av.textContent = ''; }
  else { av.style.backgroundImage = ''; av.textContent = acctName(A)[0].toUpperCase(); }
  renderPersona();
}

// --------------------------------------------------------------- login card

function renderLogin() {
  const a = S.pending ? S.pending.auth : { status: 'loggedOut' };
  if (a.status === 'qr') loginTab = 'qr';
  const guard = a.status === 'guard';
  const waiting = a.status === 'loggingIn' || a.status === 'reconnecting';
  const choosing = !guard && !waiting;
  const inApp = S.accounts.length > 0;

  $('#login-back').hidden = !inApp || !choosing;
  $('#login-title').textContent = inApp ? 'Add a Steam account' : 'Sign in to Steam';
  $('#auth-tabs').hidden = !choosing;
  $$('#auth-tabs button').forEach((b) => b.classList.toggle('active', b.dataset.tab === loginTab));
  $('#login-form').hidden = !choosing || loginTab !== 'password';
  $('#qr-panel').hidden = !choosing || loginTab !== 'qr';
  if (choosing && loginTab === 'qr') renderQr(a);
  $('#guard-form').hidden = !guard;
  $('#login-wait').hidden = !waiting;
  $('#login-wait-text').textContent = 'Signing in…';

  if (guard) {
    const g = a.guard;
    $('#guard-hint').textContent = g.type === 'email'
      ? `Steam sent a code to your email${g.domain ? ` at ${g.domain}` : ''}. Enter it below.`
      : g.code
        ? 'Open the Steam Mobile app and approve the sign-in, or type the 5-character code it shows.'
        : 'Open the Steam Mobile app and tap Approve to finish signing in.';
    const codeField = $('#guard-code').closest('.field');
    codeField.hidden = !g.code;
    $('#guard-btn').hidden = !g.code;
    $('#guard-code').required = !!g.code;
    if (g.code && document.activeElement !== $('#guard-code')) setTimeout(() => $('#guard-code').focus(), 0);
  }

  const err = guard && a.guard.lastCodeWrong ? 'That code was not accepted. Check it and try again.' : a.error;
  $('#login-error').hidden = !err;
  $('#login-error').textContent = err || '';
}

function renderQr(a) {
  const q = a.status === 'qr' ? a.qr : null;
  const svg = q && q.svg && !q.expired ? q.svg : '';
  if (changedSig('qr', svg)) $('#qr-code').innerHTML = svg;
  $('#qr-loading').hidden = !(q && !q.svg && !q.expired);
  $('#qr-scanned').hidden = !(q && q.scanned && !q.expired);
  $('#qr-idle').hidden = !!(q && !q.expired);
  $('#qr-idle-title').textContent = q && q.expired ? 'Code expired' : 'Sign in with your phone';
  $('#qr-new').lastChild.textContent = q && q.expired ? 'New code' : 'Show QR code';
  qrTick();
}

function qrTick() {
  const a = S && S.pending ? S.pending.auth : null;
  const q = a && a.status === 'qr' ? a.qr : null;
  const foot = $('#qr-foot');
  if (q && q.scanned && !q.expired) foot.textContent = 'Waiting for you to approve on your phone…';
  else if (q && q.expiresAt && !q.expired) foot.textContent = `Code refreshes in ${dur(q.expiresAt - now())}`;
  else foot.innerHTML = '&nbsp;';
}

function openLogin(prefill = '') {
  view = 'login';
  loginTab = 'password';
  $('#login-user').value = prefill;
  $('#login-pass').value = '';
  render();
  setTimeout(() => (prefill ? $('#login-pass') : $('#login-user')).focus(), 0);
}

// ---------------------------------------------------------------- dashboard

function renderDash() {
  const farm = A.mode === 'farm';
  const signedIn = A.auth.status === 'loggedIn';

  const out = A.auth.status === 'loggedOut';
  $('#signed-out').hidden = !out;
  if (out) $('#signed-out-text').textContent = A.auth.error || 'Sign in again to keep idling on it.';

  $('#mode-title').textContent = farm ? 'Card Farm' : 'Game Idler';
  $('#mode-sub').textContent = farm
    ? `Finds every game with card drops left and idles up to ${S.maxApps} of them at once.`
    : `Idle up to ${S.maxApps} games of your choice to build playtime.`;

  const busy = A.scanning && !A.active.length;
  const btn = $('#toggle-btn');
  btn.classList.toggle('btn-primary', !A.running);
  btn.classList.toggle('btn-danger', A.running);
  btn.querySelector('span').textContent = A.running ? (busy ? 'Scanning…' : 'Stop') : (farm ? 'Start farming' : 'Start idling');
  btn.disabled = !signedIn && !A.running;

  const pill = $('#status-pill');
  let cls = '', label = 'Ready';
  if (out) { cls = 'warn'; label = 'Signed out'; }
  else if (A.auth.status === 'loggingIn') { cls = 'busy'; label = 'Signing in'; }
  else if (A.auth.status === 'reconnecting') { cls = 'warn'; label = 'Reconnecting'; }
  else if (A.running && A.paused) { cls = 'warn'; label = A.resumeAt ? `Resuming in ${dur(Math.max(0, A.resumeAt - now()))}` : 'Paused: you\'re in a game'; }
  else if (A.running && busy) { cls = 'busy'; label = 'Scanning badges'; }
  else if (A.running && A.restarting) { cls = 'busy'; label = 'Refreshing games'; }
  else if (A.running) { cls = 'on'; label = farm ? 'Farming' : 'Idling'; }
  pill.className = `pill ${cls}`;
  pill.querySelector('span').textContent = label;

  $('#farm-panel').hidden = !farm;
  $('#idle-panel').hidden = farm;

  renderStatsStatic();
  renderGames();
  renderSettings();
  renderIdleList();
  renderLog();
}

function renderStatsStatic() {
  const n = A.active.length;
  $('#st-running').textContent = n;
  $('#st-max').textContent = `/ ${S.maxApps}`;
  $('#st-meter').style.width = `${(n / S.maxApps) * 100}%`;

  if (A.mode === 'farm') {
    $('#st2-label').textContent = 'Cards remaining';
    $('#st2-value').textContent = A.totals.games ? A.totals.drops : '—';
    $('#st2-sub').textContent = A.totals.games ? `across ${plural(A.totals.games, 'game')}` : 'Start to scan your badges';
    $('#st3-label').textContent = 'Next refresh';
  } else {
    $('#st2-label').textContent = 'Games selected';
    $('#st2-value').textContent = A.idleApps.length;
    $('#st2-sub').textContent = `${S.maxApps - A.idleApps.length} slots free`;
    $('#st3-label').textContent = 'Playtime this session';
  }
}

// Things that change every second.
function tick() {
  if (!S) return;
  if (!$('#qr-panel').hidden) qrTick();
  if (!A || $('#app-view').hidden || view !== 'dash') return;
  const t = now();
  if (A.running && A.paused && A.resumeAt && A.auth.status === 'loggedIn') {
    $('#status-pill span').textContent = `Resuming in ${dur(Math.max(0, A.resumeAt - t))}`;
  }
  const farm = A.mode === 'farm';
  const uptime = A.running && A.startedAt ? t - A.startedAt : 0;

  $('#st4-value').textContent = A.running ? dur(uptime) : '—';
  $('#st4-sub').textContent = A.running
    ? (farm ? `${plural(A.totals.dropped, 'card')} earned` : `since ${new Date(A.startedAt).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })}`)
    : 'Not running';

  if (farm) {
    $('#st3-value').textContent = A.restarting ? 'now' : A.nextRefreshAt ? dur(A.nextRefreshAt - t) : '—';
    $('#st3-sub').textContent = `every ${plural(A.settings.refreshMinutes, 'minute')}`;
    const parts = [];
    if (A.scanning) parts.push('Checking now…');
    else if (A.lastCheckAt) parts.push(`Checked ${ago(A.lastCheckAt)}`);
    else parts.push('Not checked yet');
    if (A.nextCheckAt && !A.scanning) parts.push(`next in ${dur(A.nextCheckAt - t, true)}`);
    $('#check-info').textContent = parts.join(' · ');
  } else {
    const total = A.running ? uptime * A.active.length : 0;
    $('#st3-value').textContent = A.running ? `${(total / 3600000).toFixed(1)}h` : '—';
    $('#st3-sub').textContent = A.running ? `${A.active.length} × ${dur(uptime, true)}` : 'Combined across games';
  }

  $$('[data-since]').forEach((el) => { el.textContent = dur(t - Number(el.dataset.since), true); });
}

function renderGames() {
  const farm = A.mode === 'farm';
  const running = A.running;
  // Farm mode shows nothing until started; idle mode previews the picked games.
  const list = running ? A.active : farm ? [] : A.idleApps;

  $('#games-title').textContent = running ? (farm ? 'Now farming' : 'Now idling') : (farm ? 'Games' : 'Ready to idle');
  $('#games-count').textContent = list.length ? `${list.length} of ${S.maxApps} slots` : '';

  if (changedSig('games', [A.id, A.mode, running, A.paused, list.map((g) => [g.appid, g.name, g.drops, g.startedAt])])) {
    $('#games').innerHTML = list.map((g) => {
      const name = g.name || `App ${g.appid}`;
      const tags = [];
      if (farm && g.drops != null) tags.push(`<span class="tag cards">${plural(g.drops, 'card')} left</span>`);
      if (farm && g.hours) tags.push(`<span class="tag">${g.hours} h played</span>`);
      if (running && g.startedAt) tags.push(`<span class="tag time" data-since="${g.startedAt}"></span>`);
      if (!running) tags.push(`<span class="tag">ID ${g.appid}</span>`);
      return `<article class="game ${running ? (A.paused ? 'paused' : '') : 'idle'}">
        <div class="game-art">
          <div class="fallback">${esc(name.slice(0, 2).toUpperCase())}</div>
          <img src="${art(g.appid)}" alt="" loading="lazy" data-err="remove">
          ${running ? `<span class="game-live"><i></i>${A.paused ? 'Paused' : farm ? 'Farming' : 'Idling'}</span>` : ''}
        </div>
        <div class="game-body">
          <div class="game-name" title="${esc(name)}">${esc(name)}</div>
          <div class="game-meta">${tags.join('')}</div>
        </div>
      </article>`;
    }).join('');
  }

  const empty = $('#games-empty');
  empty.hidden = list.length > 0;
  if (!list.length) {
    if (farm && running) {
      empty.innerHTML = `<div class="spinner"></div><b>Scanning your badges…</b><span>Looking for games with card drops left.</span>`;
    } else if (farm) {
      empty.innerHTML = `<svg viewBox="0 0 24 24"><rect x="3" y="5" width="12" height="16" rx="2"/><path d="M8 3h10a2 2 0 0 1 2 2v13"/></svg>
        <b>Ready to farm cards</b><span>Press <em>Start farming</em>. The idler checks your badges and runs up to ${S.maxApps} games with drops left.</span>`;
    } else {
      empty.innerHTML = `<svg viewBox="0 0 24 24"><path d="M12 5v14M5 12h14"/></svg>
        <b>No games picked yet</b><span>Add app IDs on the right, then press <em>Start idling</em>.</span>`;
    }
  }

  const showQueue = farm && running && A.queue.length > 0;
  $('#queue-wrap').hidden = !showQueue;
  if (showQueue) {
    $('#queue-count').textContent = `${plural(A.queue.length, 'game')} waiting for a free slot`;
    if (changedSig('queue', [A.id, A.queue.map((g) => [g.appid, g.drops])])) {
      $('#queue').innerHTML = A.queue.map((g) => `<li>${imgTag(g.appid)}<span>${esc(g.name)}</span><span class="tag cards">${plural(g.drops, 'card')}</span></li>`).join('');
    }
  }
}

function renderSettings() {
  const s = A.settings;
  const ri = $('#refresh-input');
  if (document.activeElement !== ri) ri.value = s.refreshMinutes;
  $$('#refresh-presets button').forEach((b) => b.classList.toggle('active', Number(b.dataset.v) === s.refreshMinutes));
  const cs = $('#check-select');
  if (![...cs.options].some((o) => Number(o.value) === s.checkMinutes)) cs.add(new Option(`${s.checkMinutes} min`, s.checkMinutes));
  cs.value = String(s.checkMinutes);
  $('#sort-select').value = s.sortOrder;
  $('#check-btn').disabled = !A.running || A.scanning;
}

function renderIdleList() {
  const n = A.idleApps.length;
  const badge = $('#idle-count');
  badge.textContent = `${n} / ${S.maxApps}`;
  badge.classList.toggle('full', n >= S.maxApps);
  $('#idle-left').textContent = n >= S.maxApps ? `Limit reached: Steam allows ${S.maxApps} games at once` : `${S.maxApps - n} slots left`;
  $('#idle-foot').hidden = n === 0;
  $('#add-input').disabled = n >= S.maxApps;

  if (!changedSig('chips', [A.id, A.idleApps])) return;
  $('#chips').innerHTML = A.idleApps.map((g) => `<li>
      ${imgTag(g.appid)}
      <div class="chip-text"><b>${esc(g.name || 'Looking up name…')}</b><small>${g.appid}</small></div>
      <button class="icon-btn" data-remove="${g.appid}" title="Remove">
        <svg viewBox="0 0 24 24"><path d="M18 6L6 18M6 6l12 12"/></svg>
      </button>
    </li>`).join('');
}

function renderLog() {
  const logs = A.logs;
  if (!changedSig('log', [A.id, logs.length ? logs[logs.length - 1].id : 0])) return;
  $('#log').innerHTML = logs.slice().reverse().map((l) => `<li class="${l.level}">
      <time>${new Date(l.t).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })}</time><i></i><span>${esc(l.msg)}</span>
    </li>`).join('');
}

// ------------------------------------------------------------------ redeem

const RESULT_ICONS = {
  ok: '<svg viewBox="0 0 24 24"><path d="M5 12.5l4.5 4.5L19 7.5"/></svg>',
  fail: '<svg viewBox="0 0 24 24"><path d="M18 6L6 18M6 6l12 12"/></svg>',
  skipped: '<svg viewBox="0 0 24 24"><path d="M5 12h14"/></svg>',
  pending: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="1.5"/></svg>',
  working: '<div class="spinner"></div>',
};

function parseKeys(text) {
  return [...new Set((text.toUpperCase().match(/\b[A-Z0-9]{4,6}(?:-[A-Z0-9]{4,6}){2,5}\b/g) || []))];
}

function redeemAccount() {
  return S.accounts.find((a) => a.id === redeemTarget) || A;
}

function renderRedeem() {
  if (!S.accounts.some((a) => a.id === redeemTarget)) redeemTarget = A.id;
  const sel = $('#redeem-account');
  if (changedSig('redeemAccts', S.accounts.map((a) => [a.id, acctName(a), a.auth.status]))) {
    sel.innerHTML = S.accounts.map((a) => `<option value="${a.id}" ${a.auth.status !== 'loggedIn' ? 'disabled' : ''}>${esc(acctName(a))}${a.auth.status !== 'loggedIn' ? ' (signed out)' : ''}</option>`).join('');
  }
  sel.value = redeemTarget;

  const ra = redeemAccount();
  const job = ra.redeem;
  const running = !!(job && job.running);
  const keys = parseKeys($('#keys-input').value);
  $('#key-count').textContent = plural(keys.length, 'key');
  const btn = $('#redeem-btn');
  btn.disabled = running || !keys.length || ra.auth.status !== 'loggedIn';
  btn.querySelector('span').textContent = running ? 'Redeeming…' : keys.length > 1 ? `Redeem ${keys.length} keys` : 'Redeem key';

  const results = job ? job.results : [];
  $('#redeem-empty').hidden = results.length > 0;
  $('#clear-results').hidden = !results.length || running;
  const unused = results.filter((r) => r.status !== 'ok');
  $('#copy-unused').hidden = running || !unused.length;
  const sum = $('#redeem-summary');
  sum.hidden = !results.length;
  if (results.length) {
    const ok = results.filter((r) => r.status === 'ok').length;
    const done = results.filter((r) => !['pending', 'working'].includes(r.status)).length;
    sum.textContent = running
      ? `Working on ${acctName(ra)}: ${done} of ${results.length} done`
      : `${acctName(ra)}: ${ok} of ${results.length} activated`;
  }

  if (changedSig('results', [ra.id, results])) {
    $('#redeem-results').innerHTML = results.map((r) => `<li class="${r.status}">
        <span class="st">${RESULT_ICONS[r.status] || ''}</span>
        <span class="info"><code>${esc(r.key)}</code><span class="msg">${esc(r.status === 'pending' ? 'Waiting…' : r.status === 'working' ? 'Redeeming…' : r.message)}</span></span>
        <span class="items" title="${esc(r.items.join(', '))}">${esc(r.items.join(', '))}</span>
      </li>`).join('');
  }
}

// ------------------------------------------------------------------- events

function parseAppIds(text) {
  const ids = [];
  const bad = [];
  for (const token of text.split(/[\s,;]+/).filter(Boolean)) {
    const url = token.match(/\/app\/(\d+)/);
    if (url) ids.push(Number(url[1]));
    else if (/^\d+$/.test(token)) ids.push(Number(token));
    else bad.push(token);
  }
  return { ids, bad };
}

// Sign-in
$('#login-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  $('#login-btn').disabled = true;
  await act('/api/login', { username: $('#login-user').value, password: $('#login-pass').value });
  $('#login-pass').value = '';
  $('#login-btn').disabled = false;
});

$('#guard-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const ok = await act('/api/guard', { code: $('#guard-code').value });
  if (ok) $('#guard-code').value = '';
});

$('#guard-cancel').addEventListener('click', () => act('/api/cancel-login'));

$('#login-back').addEventListener('click', () => {
  if (S.pending) act('/api/cancel-login');
  view = 'dash';
  render();
});

$$('#auth-tabs button').forEach((b) => b.addEventListener('click', () => {
  const tab = b.dataset.tab;
  if (tab === loginTab) return;
  loginTab = tab;
  const st = S.pending ? S.pending.auth.status : 'loggedOut';
  if (tab === 'qr' && st === 'loggedOut') act('/api/qr-login');
  if (tab === 'password' && st === 'qr') act('/api/cancel-login');
  render();
  if (tab === 'password') $('#login-user').focus();
}));

$('#qr-new').addEventListener('click', () => {
  const a = S.pending && S.pending.auth;
  if (a && a.status === 'qr' && !a.qr?.expired) return;
  act('/api/qr-login');
});

// Accounts
$('#acct-list').addEventListener('click', (e) => {
  const b = e.target.closest('[data-id]');
  if (!b) return;
  selId = b.dataset.id;
  if (view === 'login') {
    if (S.pending) act('/api/cancel-login');
    view = 'dash';
  }
  if (view === 'redeem') redeemTarget = selId;
  render();
});

$('#add-acct-btn').addEventListener('click', () => openLogin(''));
$('#resign-btn').addEventListener('click', () => openLogin(A.auth.accountName || ''));

$('#all-btn').addEventListener('click', () => {
  const anyRunning = S.accounts.some((a) => a.running);
  act(anyRunning ? '/api/stop-all' : '/api/start-all');
});

$('#remove-btn').addEventListener('click', async () => {
  const ok = await confirmBox(`Remove ${acctName(A)}?`,
    'This stops idling on this account and deletes its saved login and settings from this PC. You can add it again later.', 'Remove');
  if (ok) aact('/api/remove-account');
});

// Online status menu (a themed replacement for the browser's own dropdown)
let personaFocus = -1;
const personaItems = () => $$('#persona-menu li[data-v]');

function renderPersona() {
  const menu = $('#persona-menu');
  if (!menu.children.length) {
    // Visible statuses first, then the two that hide you.
    menu.innerHTML = PERSONA_ORDER.map((v) => `${v === 7 ? '<li class="sep" aria-hidden="true"></li>' : ''}
      <li role="option" data-v="${v}"><i class="${personaClass(v)}"></i>${esc(S.personaNames[v])}</li>`).join('');
  }
  $('#persona-label').textContent = S.personaNames[A.persona];
  $('#persona-dot').className = personaClass(A.persona);
  personaItems().forEach((li) => {
    const sel = Number(li.dataset.v) === A.persona;
    li.classList.toggle('sel', sel);
    li.setAttribute('aria-selected', sel);
  });
}

function setPersonaMenu(open) {
  $('#persona-menu').hidden = !open;
  $('#persona-btn').setAttribute('aria-expanded', open);
  personaFocus = open ? personaItems().findIndex((li) => Number(li.dataset.v) === A.persona) : -1;
  personaItems().forEach((li, i) => li.classList.toggle('focus', i === personaFocus));
}

function pickPersona(v) {
  setPersonaMenu(false);
  if (v === A.persona) return;
  A.persona = v; // show it right away; the server confirms on the next update
  renderPersona();
  aact('/api/persona', { persona: v });
}

$('#persona-btn').addEventListener('click', () => setPersonaMenu($('#persona-menu').hidden));
$('#persona-menu').addEventListener('click', (e) => {
  const li = e.target.closest('li[data-v]');
  if (li) pickPersona(Number(li.dataset.v));
});
document.addEventListener('click', (e) => {
  if (!$('#persona-menu').hidden && !e.target.closest('#persona')) setPersonaMenu(false);
});
$('#persona').addEventListener('keydown', (e) => {
  const menu = $('#persona-menu');
  if (menu.hidden) {
    if (['ArrowUp', 'ArrowDown'].includes(e.key)) { e.preventDefault(); setPersonaMenu(true); }
    return;
  }
  const items = personaItems();
  if (e.key === 'Escape') { setPersonaMenu(false); $('#persona-btn').focus(); }
  else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault();
    personaFocus = (personaFocus + (e.key === 'ArrowDown' ? 1 : items.length - 1)) % items.length;
    items.forEach((li, i) => li.classList.toggle('focus', i === personaFocus));
  } else if ((e.key === 'Enter' || e.key === ' ') && personaFocus >= 0) {
    e.preventDefault();
    pickPersona(Number(items[personaFocus].dataset.v));
    $('#persona-btn').focus();
  } else if (e.key === 'Tab') setPersonaMenu(false);
});

// Dashboard
$('#toggle-btn').addEventListener('click', async () => {
  const btn = $('#toggle-btn');
  btn.disabled = true;
  await aact(A.running ? '/api/stop' : '/api/start');
  btn.disabled = false;
});

$$('.mode[data-mode]').forEach((b) => b.addEventListener('click', async () => {
  const mode = b.dataset.mode;
  if (view === 'login' && S.pending) act('/api/cancel-login');
  view = 'dash';
  if (mode !== A.mode) {
    if (A.running) {
      const what = A.mode === 'farm' ? 'card farming' : 'idling';
      const ok = await confirmBox(`Switch to ${mode === 'farm' ? 'Card Farm' : 'Game Idler'}?`, `This stops ${what} on ${acctName(A)} and closes its running games.`, 'Switch');
      if (!ok) { render(); return; }
    }
    aact('/api/mode', { mode });
  }
  render();
}));

$$('.mode[data-view]').forEach((b) => b.addEventListener('click', () => {
  if (view === 'login' && S.pending) act('/api/cancel-login');
  view = b.dataset.view;
  redeemTarget = A.id;
  render();
}));

let settingsTimer;
function saveSettings(patch) {
  clearTimeout(settingsTimer);
  settingsTimer = setTimeout(() => aact('/api/settings', patch), 250);
}
$$('#refresh-presets button').forEach((b) => b.addEventListener('click', () => {
  $('#refresh-input').value = b.dataset.v;
  saveSettings({ refreshMinutes: Number(b.dataset.v) });
}));
$('#refresh-input').addEventListener('change', (e) => {
  const v = Math.round(Number(e.target.value));
  if (!Number.isFinite(v) || v < 1) { toast('Refresh interval must be at least 1 minute.', 'error'); e.target.value = A.settings.refreshMinutes; return; }
  saveSettings({ refreshMinutes: Math.min(1440, v) });
});
$('#refresh-input').addEventListener('keydown', (e) => { if (e.key === 'Enter') e.target.blur(); });
$('#check-select').addEventListener('change', (e) => saveSettings({ checkMinutes: Number(e.target.value) }));
$('#sort-select').addEventListener('change', (e) => saveSettings({ sortOrder: e.target.value }));
$('#check-btn').addEventListener('click', () => aact('/api/check-now'));

$('#add-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const input = $('#add-input');
  const { ids, bad } = parseAppIds(input.value);
  if (bad.length) { toast(`Couldn't read: ${bad.slice(0, 3).join(', ')}. Use numeric app IDs or store links.`, 'error'); return; }
  if (!ids.length) return;
  const current = A.idleApps.map((g) => g.appid);
  const fresh = ids.filter((id) => !current.includes(id));
  if (!fresh.length) { toast('Already in your list.'); input.value = ''; return; }
  const next = [...current, ...fresh];
  if (next.length > S.maxApps) {
    toast(`Steam allows ${S.maxApps} games at once. You have room for ${S.maxApps - current.length} more.`, 'error');
    return;
  }
  if (await aact('/api/idle-apps', { appids: next })) input.value = '';
});

$('#chips').addEventListener('click', (e) => {
  const btn = e.target.closest('[data-remove]');
  if (!btn) return;
  const id = Number(btn.dataset.remove);
  aact('/api/idle-apps', { appids: A.idleApps.map((g) => g.appid).filter((x) => x !== id) });
});

$('#clear-btn').addEventListener('click', async () => {
  if (await confirmBox('Clear all games?', 'This removes every game from this account\'s idle list.', 'Clear')) {
    aact('/api/idle-apps', { appids: [] });
  }
});

// Redeem
$('#keys-input').addEventListener('input', () => renderRedeem());
$('#redeem-account').addEventListener('change', (e) => { redeemTarget = e.target.value; renderRedeem(); });
$('#redeem-btn').addEventListener('click', async () => {
  const keys = parseKeys($('#keys-input').value);
  if (!keys.length) return;
  const ra = redeemAccount();
  if (await act('/api/redeem', { account: ra.id, keys })) $('#keys-input').value = '';
  renderRedeem();
});
$('#clear-results').addEventListener('click', () => act('/api/redeem-clear', { account: redeemAccount().id }));
$('#copy-unused').addEventListener('click', async () => {
  const ra = redeemAccount();
  const keys = (ra.redeem?.results || []).filter((r) => r.status !== 'ok').map((r) => r.key);
  try {
    await navigator.clipboard.writeText(keys.join('\n'));
    toast(`Copied ${plural(keys.length, 'key')}.`, 'ok');
  } catch {
    $('#keys-input').value = keys.join('\n');
    renderRedeem();
    toast('Put the unused keys back in the box.');
  }
});

document.addEventListener('keydown', (e) => { if (e.key === 'Escape' && !$('#modal').hidden) $('#modal-no').click(); });

// Game art that fails to load: hide it (image error events don't bubble, so listen in the capture phase).
document.addEventListener('error', (e) => {
  const el = e.target;
  if (!(el instanceof HTMLImageElement) || !el.dataset.err) return;
  if (el.dataset.err === 'remove') el.remove();
  else el.style.visibility = 'hidden';
}, true);

// No browser context menu or reload shortcuts in the desktop window (text boxes keep theirs).
document.addEventListener('contextmenu', (e) => {
  if (!e.target.closest('input, textarea')) e.preventDefault();
});
document.addEventListener('keydown', (e) => {
  if (e.key === 'F5' || (e.ctrlKey && e.key.toLowerCase() === 'r')) e.preventDefault();
});

// Title bar buttons.
const appWindow = window.__TAURI__.window.getCurrentWindow();
$('#tb-min').addEventListener('click', () => appWindow.minimize());
$('#tb-max').addEventListener('click', () => appWindow.toggleMaximize());
$('#tb-close').addEventListener('click', () => appWindow.close());
async function syncMaximized() {
  const max = await appWindow.isMaximized();
  document.body.classList.toggle('maximized', max);
  $('#tb-max').title = max ? 'Restore' : 'Maximise';
}
appWindow.onResized(syncMaximized);
syncMaximized();

setInterval(tick, 1000);
connect();
