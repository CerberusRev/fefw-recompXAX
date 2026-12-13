import './theme.css';
import './layout.css';
import './components.css';
import { listen } from '@tauri-apps/api/event';
import { api, esc, icon, refreshIcons, errText, toast } from './util.js';
import { t, initLang, getLang } from './i18n.js';
import { languageButton } from './languageMenu.js';
import * as play from './pages/play.js';
import * as mods from './pages/mods.js';
import * as settings from './pages/settings.js';
import * as about from './pages/about.js';
import { upd, notify, checkNow, available } from './update.js';

const PAGES = {
  play: { mod: play, key: 'nav.play', icon: 'play' },
  mods: { mod: mods, key: 'nav.mods', icon: 'package' },
  settings: { mod: settings, key: 'nav.settings', icon: 'settings' },
  about: { mod: about, key: 'nav.about', icon: 'info' },
};

const nav = document.getElementById('nav');
const view = document.getElementById('view');
let current = null;
let visits = 0;
let statusHandler = null;
let setupHandler = null;
let logHandler = null;
let languageHandler = null;
let leaveHandler = null;

const ctx = {
  go,
  onStatus(fn) { statusHandler = fn; },
  onSetup(fn) { setupHandler = fn; },
  onLog(fn) { logHandler = fn; },
};

function drawNav() {
  nav.innerHTML =
    `<div class="brand"><img class="mark" src="/icon.png" alt=""><span class="name">${esc(t('brand.name'))}</span></div>` +
    Object.entries(PAGES)
      .map(([id, p]) => `<button class="nav-item ${id === current ? 'active' : ''}" data-page="${id}">${icon(p.icon)}<span class="label">${esc(t(p.key))}</span></button>`)
      .join('') +
    (available() || upd.status.state === 'done'
      ? `<button class="nav-item update-pill" data-page="about">${icon('circle-arrow-up')}<span class="label">${esc(
          upd.status.state === 'done' ? t('nav.restartUpdate') : t('nav.updateTo', { version: upd.check.latest.version }),
        )}</span></button>`
      : '');
  nav.querySelectorAll('[data-page]').forEach((b) => b.addEventListener('click', () => go(b.dataset.page)));
  nav.append(...languageButton(redrawForLang));
  refreshIcons();
}

/** Repaints the chrome. Translations come from a language pack, so they are escaped like any other text. */
function drawShell() {
  document.title = t('window.title');
  nav.setAttribute('aria-label', t('nav.main'));
  drawNav();
}

/** Redraws the shell and the open page after the interface language changed. */
function redrawForLang() {
  drawShell();
  // none while a page is still loading: it draws itself in the new language when it is ready
  if (languageHandler) {
    languageHandler();
    refreshIcons();
  }
}

async function go(page, opts = {}) {
  if (leaveHandler) {
    const fn = leaveHandler;
    leaveHandler = null;
    try {
      fn();
    } catch {
      // ignore cleanup errors when leaving a page
    }
  }
  current = page;
  statusHandler = null;
  setupHandler = null;
  logHandler = null;
  languageHandler = null;
  drawNav();
  view.scrollTop = 0;
  const visit = String(++visits);
  view.dataset.visit = visit;
  // How the page redraws itself in a new language without losing what is on it. A page that was left while it
  // loaded must not take this over from the one on show.
  const onLanguage = (fn) => {
    if (view.dataset.visit === visit) languageHandler = fn;
  };
  const onLeave = (fn) => {
    if (view.dataset.visit === visit) leaveHandler = fn;
  };
  try {
    await PAGES[page].mod.render(view, { ...ctx, onLanguage, onLeave, ...opts });
  } catch (e) {
    view.innerHTML = `<div class="page"><div class="banner danger">${icon('circle-x')}<div>${esc(errText(e))}</div></div></div>`;
    toast(errText(e), 'error');
  }
  refreshIcons();
}

async function boot() {
  await listen('game-status', (ev) => statusHandler && statusHandler(ev.payload));
  await listen('setup-status', (ev) => setupHandler && setupHandler(ev.payload));
  await listen('setup-log', (ev) => logHandler && logHandler(ev.payload));
  await listen('update-status', (ev) => {
    upd.status = ev.payload;
    notify();
  });
  upd.listeners.add(drawNav);
  let cfg = { dump_dir: '' };
  try {
    cfg = await api('get_config');
  } catch (e) {
    toast(errText(e), 'error');
  }
  await initLang(() => redrawForLang());
  drawShell();
  go('play', { firstRun: !cfg.dump_dir });
  // quietly: a failure only shows on the About page; none when RecompLauncher updates the game (About and Check now still say so)
  if (!cfg.skip_update_check && !(await api('update_managed').catch(() => false))) checkNow();
}

boot();

export { redrawForLang, getLang };
