// Stands in for the Rust side so the launcher runs in a plain browser, for screenshots (capture.mjs puts this module in
// front of src/main.js). `?scenario=` picks the state to show. Not part of the app: `npm run build` never includes it.
import { mockIPC, mockWindows } from '@tauri-apps/api/mocks';
import '@fontsource-variable/open-sans';
import '@fontsource/cascadia-mono';
import conf from '../src-tauri/tauri.conf.json';

// A made-up release-package install on Windows, which is what most players have.
const INSTALL = 'C:/Games/fefw-recomp';
const DUMP = 'D:/Dumps/FortunesWeave';
const UPDATE = '131072';

const config = {
  repo_dir: '', dump_dir: DUMP, game_dir: '', jobs: 0, minimize_on_play: false, skip_update_check: true,
  send_reports: false, reports_prompted: true, decky_declined: false, runner: '', lang: 'en',
  lsfg: false, lsfg_multiplier: 2, lsfg_flow_scale: '1', lsfg_performance: false,
};

const candidate = {
  kind: 'update',
  version: UPDATE,
  path: `${DUMP}/updates/${UPDATE}`,
  exefs: `${DUMP}/updates/${UPDATE}/exefs`,
  romfs: `${DUMP}/updates/${UPDATE}/romfs`,
  ok: true,
  checks: [
    ...['main', 'sdk', 'subsdk0', 'subsdk1', 'subsdk2', 'rtld'].map((f) => `exefs/${f}`),
    'romfs/',
    'exefs/main is decrypted',
    `supported version (update ${UPDATE})`,
  ].map((label) => ({ label, ok: true })),
};

const STEPS = [
  ['build', 'Recompile the game code from your dump'],
  ['shaders', 'Translate the shaders'],
  ['ini', 'Write fefw.ini'],
  ['prepare', 'Prepare the shaders for your GPU'],
];

function setupStatus({ running, log = [] } = {}) {
  return {
    progress: running ?? { state: 'idle', step: '', done: 0, total: 0, message: '' },
    steps: STEPS.map(([id, title]) => ({ id, title, detail: '', state: !running ? 'done' : id === running.step ? 'running' : 'todo' })),
    complete: !running,
    tools: [],
    log,
    jobs: 15,
    package: true,
    cpu_problem: null,
    cpu_note: null,
  };
}

const found = (detail) => ({ found: true, detail });

const nowSec = Math.floor(Date.now() / 1000);
const daysAgo = (n) => nowSec - n * 86400;

/** Crisp offline 16:9 thumbnail cards for deterministic README screenshots (no external requests in CI). */
const thumbSvg = (bg1, bg2, accent, shape) => {
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 320 180">
    <defs>
      <linearGradient id="g" x1="0" y1="0" x2="1" y2="1">
        <stop offset="0%" stop-color="${bg1}"/>
        <stop offset="100%" stop-color="${bg2}"/>
      </linearGradient>
    </defs>
    <rect width="320" height="180" fill="url(#g)"/>
    <circle cx="265" cy="36" r="68" fill="${accent}" fill-opacity="0.14"/>
    <circle cx="48" cy="158" r="82" fill="${accent}" fill-opacity="0.1"/>
    ${shape}
  </svg>`;
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`;
};

const browseItems = [
  {
    source: 'registry',
    id: 'gb-745602',
    gamebanana_id: '745602',
    name: 'Classic UI & Crest Overhaul',
    author: 'Community',
    summary: 'Crisp high-resolution portraits, cleaner battle HUD frames, and restored crest motifs across menus.',
    thumbnail_url: thumbSvg(
      '#1e244c',
      '#11142b',
      '#e5b869',
      '<path d="M160 36l42 24v48l-42 36-42-36V60z" fill="none" stroke="#e5b869" stroke-width="5" stroke-linejoin="round"/><path d="M160 56l24 14v28l-24 20-24-20V70z" fill="#e5b869" fill-opacity="0.22"/>',
    ),
    page_url: 'https://gamebanana.com/mods/745602',
    category: 'UI',
    version: '1.2',
    updated_at: daysAgo(2),
    downloads: 4820,
    likes: 184,
    views: 19200,
  },
  {
    source: 'gamebanana',
    id: '739407',
    gamebanana_id: '739407',
    name: 'Character & Class Editor',
    author: 'worldofpain',
    summary: 'Edit unit growths, starting classes, and weapon ranks with an in-game F1 panel.',
    thumbnail_url: thumbSvg(
      '#192a47',
      '#0f182c',
      '#6cc7ff',
      '<rect x="108" y="46" width="104" height="88" rx="10" fill="none" stroke="#6cc7ff" stroke-width="4"/><line x1="126" y1="74" x2="194" y2="74" stroke="#6cc7ff" stroke-width="4" stroke-linecap="round"/><line x1="126" y1="96" x2="176" y2="96" stroke="#6cc7ff" stroke-width="4" stroke-linecap="round" stroke-opacity="0.7"/><line x1="126" y1="114" x2="162" y2="114" stroke="#6cc7ff" stroke-width="4" stroke-linecap="round" stroke-opacity="0.45"/>',
    ),
    page_url: 'https://gamebanana.com/mods/739407',
    category: 'Other/Misc',
    version: '1.4',
    updated_at: daysAgo(4),
    downloads: 3290,
    likes: 112,
    views: 14100,
  },
  {
    source: 'gamebanana',
    id: '741220',
    gamebanana_id: '741220',
    name: 'Orchestral Battle Themes',
    author: 'LyraAudio',
    summary: 'Remastered live-instrument arrangements for map themes and boss encounters.',
    thumbnail_url: thumbSvg(
      '#2d1d46',
      '#161028',
      '#c58bff',
      '<path d="M128 122V62l68-14v60" fill="none" stroke="#c58bff" stroke-width="5" stroke-linecap="round" stroke-linejoin="round"/><circle cx="116" cy="122" r="12" fill="#c58bff" fill-opacity="0.3" stroke="#c58bff" stroke-width="4"/><circle cx="184" cy="108" r="12" fill="#c58bff" fill-opacity="0.3" stroke="#c58bff" stroke-width="4"/>',
    ),
    page_url: 'https://gamebanana.com/mods/741220',
    category: 'Sounds',
    version: '2.0',
    updated_at: daysAgo(6),
    downloads: 2150,
    likes: 96,
    views: 9400,
  },
  {
    source: 'gamebanana',
    id: '743891',
    gamebanana_id: '743891',
    name: 'Tactical Camera & Zoom',
    author: 'Kestrel',
    summary: 'Wider tactical map camera angles and smoother zoom transitions during player phase.',
    thumbnail_url: thumbSvg(
      '#163038',
      '#0d1c24',
      '#5eead4',
      '<circle cx="160" cy="90" r="38" fill="none" stroke="#5eead4" stroke-width="4"/><circle cx="160" cy="90" r="12" fill="#5eead4" fill-opacity="0.28" stroke="#5eead4" stroke-width="3"/><path d="M160 38v14M160 128v14M108 90h14M198 90h14" stroke="#5eead4" stroke-width="4" stroke-linecap="round"/>',
    ),
    page_url: 'https://gamebanana.com/mods/743891',
    category: 'Gameplay',
    version: '1.0',
    updated_at: daysAgo(10),
    downloads: 1640,
    likes: 71,
    views: 6800,
  },
];

/** Replies every scenario shares: a command name, then its value or a function of the arguments. */
const defaults = {
  platform: 'windows',
  get_config: config,
  ui_language: 'en',
  list_locales: [],
  get_overview: { repo_dir: INSTALL, repo_ok: true, game_dir: INSTALL, exe: `${INSTALL}/fefw.exe`, exe_exists: true },
  setup_status: setupStatus(),
  validate_dump: {
    path: DUMP, exists: true, errors: [], candidates: [candidate], chosen: candidate,
    dlc_dir: `${DUMP}/dlc`, dlc: ['04007EF01F8AF001'],
  },
  game_status: { seq: 0, state: 'idle', stopping: false, stopped: false, code: null, crashed: false, files: [], message: '' },
  stop_game: null,
  memory_warning: null,
  steam_status: { available: false },
  decky_offer: null,
  gpu_info: { known: true, nvidia: true, amd: false, intel: false },
  read_settings: {
    game_dir: INSTALL,
    game_exists: true,
    controls_exists: true,
    is_package: true,
    game: {
      'fefw.output': '1440p', 'fefw.fps60': '1', 'fefw.render_ratio': '0.67', 'fefw.shadow_size': '4096',
      'fefw.quality': 'docked', 'dlss.upscaler': 'dlss',
    },
    controls: {},
  },
  upscaler_files: {
    fsr_upscaling: found(`${INSTALL}/upscalers/fsr3`),
    fsr_framegen: found(`${INSTALL}/upscalers/fsr3`),
    dlss: found(`${INSTALL}/upscalers/streamline`),
    dlss_framegen: found(`${INSTALL}/upscalers/streamline`),
    dlss_dir: `${INSTALL}/upscalers/streamline`,
    dlss_unused: [],
    xess: found(`${INSTALL}/upscalers/xess`),
  },
  list_mods: {
    mods_dir: `${INSTALL}/mods`,
    mods_dir_exists: true,
    dll_mods: true,
    needs_rebuild: false,
    mods: [
      {
        folder: '01-Classic-UI-Overhaul',
        name: 'Classic UI & Crest Overhaul',
        enabled: true,
        top_level: true,
        has_romfs: true,
        has_exefs_patches: false,
        has_dll: false,
        has_sites: false,
        needs_rebuild: false,
        sites_error: null,
        file_count: 42,
        size_bytes: 18_400_000,
        version: '1.2',
        author: 'Community',
        description: null,
        source: { kind: 'registry', id: 'gb-745602', gamebanana_id: '745602', catalog_version: '1.2', updated_at: daysAgo(2) },
        thumbnail_data_url: null,
        overridden_by: [],
        overrides: [],
      },
      {
        folder: '02-Character-Editor',
        name: 'Character & Class Editor',
        enabled: true,
        top_level: true,
        has_romfs: false,
        has_exefs_patches: false,
        has_dll: true,
        has_sites: true,
        needs_rebuild: false,
        sites_error: null,
        file_count: 3,
        size_bytes: 620_000,
        version: '1.3',
        author: 'worldofpain',
        description: null,
        source: { kind: 'gamebanana', id: '739407', gamebanana_id: '739407', catalog_version: '1.3', updated_at: daysAgo(12) },
        thumbnail_data_url: null,
        overridden_by: [],
        overrides: [],
      },
    ],
  },
  browse_mods: {
    items: browseItems,
    page: 1,
    has_more: true,
    registry_error: null,
    gamebanana_error: null,
  },
  fetch_status: { state: 'idle', kind: '', message: '', done: 0, total: 0 },
  update_status: { state: 'idle', phase: '', done: 0, total: 0, message: '' },
  check_update: { current: conf.version, latest: null, newer: false, package: true },
  'plugin:app|version': conf.version,
};

/** What each scenario changes. */
const SCENARIOS = {
  ready: {},
  building: {
    get_overview: { ...defaults.get_overview, exe_exists: false },
    setup_status: setupStatus({
      running: { state: 'running', step: 'build', done: 214, total: 486, message: 'Compiling: 214 of 486' },
      log: ['Recompiling the game code from your dump', 'Game files match update 131072', 'Game code translated', 'Compiling: 214 of 486'],
    }),
  },
};

const name = new URLSearchParams(location.search).get('scenario') ?? 'ready';
if (!SCENARIOS[name]) throw new Error(`unknown scenario: ${name}`);
const replies = { ...defaults, ...SCENARIOS[name] };

// Commands with no reply here. The launcher swallows some failed calls, so capture.mjs reads this list and fails on it.
window.__unmocked = [];

mockWindows('main');
mockIPC(
  (cmd, args) => {
    if (!(cmd in replies)) {
      window.__unmocked.push(cmd);
      throw new Error(`no mock reply for ${cmd}`);
    }
    const reply = replies[cmd];
    // a copy: a page must not be able to change what the next call returns
    return structuredClone(typeof reply === 'function' ? reply(args) : reply);
  },
  { shouldMockEvents: true },
);

// The theme asks for Windows fonts. Naming bundled ones keeps captures the same on every machine, CI included.
const root = document.documentElement.style;
root.setProperty('--font-ui', '"Open Sans Variable", sans-serif');
root.setProperty('--font-display', '"Open Sans Variable", sans-serif');
root.setProperty('--font-mono', '"Cascadia Mono", monospace');
