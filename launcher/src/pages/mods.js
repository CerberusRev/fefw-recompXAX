import { listen } from '@tauri-apps/api/event';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { api, esc, icon, refreshIcons, errText, toast } from '../util.js';
import { t } from '../i18n.js';

function formatBytes(bytes) {
  if (!Number.isFinite(bytes) || bytes < 1024) return `${bytes || 0} B`;
  const kb = bytes / 1024;
  if (kb < 1024) return `${kb < 10 ? kb.toFixed(1) : Math.round(kb)} KB`;
  const mb = kb / 1024;
  if (mb < 1024) return `${mb < 10 ? mb.toFixed(1) : Math.round(mb)} MB`;
  const gb = mb / 1024;
  return `${gb.toFixed(2)} GB`;
}

function formatCount(n) {
  if (!Number.isFinite(n)) return '0';
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1000) return `${(n / 1000).toFixed(1)}k`;
  return String(n);
}

function formatRelativeDate(unixSec) {
  if (!unixSec) return '';
  const nowSec = Math.floor(Date.now() / 1000);
  const diff = Math.max(0, nowSec - unixSec);
  if (diff < 3600) return t('mods.browse.justNow');
  if (diff < 86400) return t('mods.browse.hoursAgo', { count: Math.floor(diff / 3600) });
  if (diff < 86400 * 14) return t('mods.browse.daysAgo', { count: Math.floor(diff / 86400) });
  if (diff < 86400 * 60) return t('mods.browse.weeksAgo', { count: Math.floor(diff / (86400 * 7)) });
  return new Date(unixSec * 1000).toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
}

function formatDate(unixSec) {
  if (!unixSec) return '';
  return new Date(unixSec * 1000).toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
}

function conflictCount(groups) {
  return groups.reduce((sum, g) => sum + g.total_files, 0);
}

export async function render(el, ctx) {
  const visit = el.dataset.visit;
  const isActive = () => el.dataset.visit === visit;

  let snap = await api('list_mods');
  if (!isActive()) return;

  let activeTab = 'installed'; // 'installed' | 'browse'
  let query = '';
  let busy = false;
  let confirmDelete = null;
  let dragFolder = null;
  let dropActive = false;
  let installState = null; // { preview, items: [{ id, checked, target_name, replace_existing }] }
  let activeMenu = null;
  const openDetails = new Set();

  // Browse tab state
  let browseSource = 'all'; // 'all' | 'registry' | 'gamebanana'
  let browseSort = 'popular'; // 'popular' | 'updated' | 'newest' | 'downloads'
  let browseQuery = '';
  let browseLoaded = false;
  let browseLoading = false;
  let browseLoadingMore = false;
  let browsePage = 1;
  let browseHasMore = false;
  let browseItems = [];
  let browseError = null;
  let browseRetryPage = null;
  let browseReqSeq = 0;
  let searchTimer = null;

  // Detail modal state
  let detailState = null; // { seq, loading, item, detail, error, downloadingFileId, progress, returnFocusSelector }
  let detailSeq = 0;
  let stageSeq = 0;
  let pendingFocusSelector = null;

  function closeMenu() {
    if (activeMenu) {
      activeMenu.remove();
      activeMenu = null;
    }
  }

  function stripFolderPrefixes(folder) {
    return folder.replace(/^[_-]+/, '').replace(/^(\d+[-_])+/, '');
  }

  function installedStateFor(item) {
    const gbId = item.gamebanana_id || (item.source === 'gamebanana' ? item.id : null);
    const matches = snap.mods.filter(
      (m) =>
        m.source &&
        ((m.source.kind === item.source && m.source.id === item.id) ||
          (gbId && (m.source.gamebanana_id === gbId || (m.source.kind === 'gamebanana' && m.source.id === gbId)))),
    );
    if (matches.length === 0) return { installed: false, updateAvailable: false, folder: null };
    const updateAvailable = matches.some((m) => {
      const newerTime = Boolean(item.updated_at && m.source.updated_at && item.updated_at > m.source.updated_at);
      const savedVer = m.source.catalog_version ?? m.version;
      const newerVer = Boolean(item.version && savedVer && item.version.trim() !== savedVer.trim());
      return newerTime || newerVer;
    });
    return { installed: true, updateAvailable, folder: matches[0].folder };
  }

  async function loadBrowse(reset = true, pageOverride = null) {
    const req = ++browseReqSeq;
    const nextPage = pageOverride ?? (reset ? 1 : browsePage + 1);
    if (reset) {
      browseLoading = true;
      browseError = null;
      browseRetryPage = null;
      browseItems = [];
      browseHasMore = false;
    } else {
      browseLoadingMore = true;
      browseError = null;
    }
    draw();
    try {
      const res = await api('browse_mods', {
        source: browseSource,
        sort: browseSort,
        query: browseQuery,
        page: nextPage,
      });
      if (!isActive() || req !== browseReqSeq) return;
      const errMsg = res.gamebanana_error || res.registry_error || null;
      if (!reset && pageOverride == null && errMsg && res.items.length === 0) {
        // Keep current page and Load more state so the user can retry without losing remaining pages.
        browseError = errMsg;
        browseRetryPage = nextPage;
      } else {
        browseLoaded = true;
        browsePage = reset ? res.page : Math.max(browsePage, res.page);
        browseHasMore = res.has_more;
        if (reset) {
          browseItems = res.items;
        } else {
          const seen = new Set(browseItems.map((i) => `${i.source}:${i.id}`));
          const seenGb = new Set(browseItems.map((i) => i.gamebanana_id).filter(Boolean));
          for (const it of res.items) {
            if (seen.has(`${it.source}:${it.id}`)) continue;
            if (it.gamebanana_id && seenGb.has(it.gamebanana_id)) continue;
            browseItems.push(it);
          }
        }
        browseError = browseItems.length === 0 ? errMsg : res.gamebanana_error || null;
        browseRetryPage = browseError ? nextPage : null;
      }
    } catch (e) {
      if (!isActive() || req !== browseReqSeq) return;
      browseError = errText(e);
      browseRetryPage = nextPage;
    } finally {
      if (isActive() && req === browseReqSeq) {
        browseLoading = false;
        browseLoadingMore = false;
        draw();
      }
    }
  }

  async function openModDetail(item, autoInstallSingle = false, returnFocusSelector = null) {
    const seq = ++detailSeq;
    detailState = {
      seq,
      loading: true,
      item,
      detail: null,
      error: null,
      downloadingFileId: null,
      progress: null,
      returnFocusSelector,
    };
    draw();
    try {
      const detail = await api('mod_detail', { source: item.source, id: item.id });
      if (!isActive() || !detailState || detailState.seq !== seq) return;
      detailState.loading = false;
      detailState.detail = detail;
      if (autoInstallSingle && detail.files.length === 1) {
        draw();
        await startRemoteDownload(detail.files[0]);
        return;
      }
    } catch (e) {
      if (!isActive() || !detailState || detailState.seq !== seq) return;
      detailState.loading = false;
      detailState.error = errText(e);
    }
    draw();
  }

  function closeDetailModal() {
    if (!detailState || detailState.downloadingFileId) return;
    pendingFocusSelector = detailState.returnFocusSelector;
    detailState = null;
    draw();
  }

  function makeInstallState(preview, installedStem = null) {
    return {
      preview,
      items: preview.candidates.map((c) => {
        const useInstalledTarget = preview.candidates.length === 1 && installedStem && !c.existing_folder;
        return {
          id: c.id,
          checked: !(c.switch_nso_files?.length > 0),
          target_name: useInstalledTarget ? installedStem : c.target_name,
          replace_existing: Boolean(c.existing_folder || useInstalledTarget),
        };
      }),
    };
  }

  async function startRemoteDownload(file) {
    if (!detailState?.detail || detailState.downloadingFileId || busy) return;
    const myDetailSeq = detailState.seq;
    const myStageSeq = ++stageSeq;
    const item = detailState.detail.item;
    detailState.downloadingFileId = file.id;
    detailState.progress = { done: 0, total: file.size_bytes || 0 };
    draw();
    try {
      const preview = await api('download_remote_mod', { item, file });
      if (!isActive() || myStageSeq !== stageSeq || !detailState || detailState.seq !== myDetailSeq) {
        api('cancel_mod_install', { sessionId: preview.session_id }).catch(() => {});
        return;
      }
      const installedMatch = installedStateFor(item);
      const installedStem = installedMatch.folder && !installedMatch.folder.includes('/') ? stripFolderPrefixes(installedMatch.folder) : null;
      detailState = null;
      installState = makeInstallState(preview, installedStem);
    } catch (e) {
      if (detailState && detailState.seq === myDetailSeq) {
        detailState.downloadingFileId = null;
        detailState.progress = null;
      }
      toast(errText(e), 'error');
    }
    draw();
  }

  function openInstallMenu(anchor) {
    closeMenu();
    const menu = document.createElement('div');
    menu.className = 'pop-menu';
    menu.setAttribute('role', 'menu');
    menu.innerHTML = `
      <button type="button" class="nav-item" role="menuitem" data-pick="archive">${icon('file-archive')}<span>${esc(t('mods.install.fromArchive'))}</span></button>
      <button type="button" class="nav-item" role="menuitem" data-pick="folder">${icon('folder-open')}<span>${esc(t('mods.install.fromFolder'))}</span></button>
    `;
    document.body.appendChild(menu);
    refreshIcons();

    const r = anchor.getBoundingClientRect();
    const mw = menu.offsetWidth || 200;
    const left = Math.min(Math.max(8, r.right - mw), window.innerWidth - mw - 8);
    const top = Math.min(r.bottom + 6, window.innerHeight - menu.offsetHeight - 8);
    menu.style.left = `${left}px`;
    menu.style.top = `${top}px`;

    menu.querySelector('[data-pick="archive"]')?.addEventListener('click', () => {
      closeMenu();
      pickAndInspect('archive');
    });
    menu.querySelector('[data-pick="folder"]')?.addEventListener('click', () => {
      closeMenu();
      pickAndInspect('folder');
    });

    const onOutside = (ev) => {
      if (!menu.contains(ev.target) && ev.target !== anchor && !anchor.contains(ev.target)) {
        closeMenu();
        document.removeEventListener('pointerdown', onOutside, true);
      }
    };
    document.addEventListener('pointerdown', onOutside, true);
    activeMenu = menu;
  }

  async function pickAndInspect(kind) {
    if (busy) return;
    try {
      const path =
        kind === 'archive'
          ? await api('pick_mod_archive')
          : await api('pick_folder', { title: t('mods.install.pickFolderTitle'), start: null });
      if (!path || !isActive()) return;
      await inspectPath(path);
    } catch (e) {
      toast(errText(e), 'error');
    }
  }

  async function inspectPath(path) {
    if (busy || detailState?.downloadingFileId || !isActive()) return;
    const myStageSeq = ++stageSeq;
    if (installState) {
      api('cancel_mod_install', { sessionId: installState.preview.session_id }).catch(() => {});
      installState = null;
    }
    busy = true;
    draw();
    try {
      const preview = await api('inspect_mod_source', { path });
      if (!isActive() || myStageSeq !== stageSeq) {
        api('cancel_mod_install', { sessionId: preview.session_id }).catch(() => {});
        return;
      }
      installState = makeInstallState(preview);
    } catch (e) {
      toast(errText(e), 'error');
    } finally {
      busy = false;
      draw();
    }
  }

  function closeInstallModal(cancelBackend = true) {
    if (!installState) return;
    const sid = installState.preview.session_id;
    installState = null;
    if (cancelBackend) {
      api('cancel_mod_install', { sessionId: sid }).catch(() => {});
    }
    draw();
  }

  async function confirmInstall() {
    if (!installState || busy) return;
    const selections = installState.items
      .filter((it) => it.checked)
      .map((it) => ({ id: it.id, target_name: it.target_name, replace_existing: it.replace_existing }));
    if (selections.length === 0) {
      toast(t('mods.install.selectOne'), 'error');
      return;
    }
    const sid = installState.preview.session_id;
    busy = true;
    draw();
    try {
      const res = await api('install_staged_mods', { sessionId: sid, selections });
      installState = null;
      snap = res.snapshot;
      toast(
        t(res.installed === 1 ? 'mods.install.doneOne' : 'mods.install.doneMany', { count: res.installed }),
        'ok',
      );
    } catch (e) {
      // Cancel the session in case install_staged_mods rejected before consuming it (e.g. while setup runs).
      api('cancel_mod_install', { sessionId: sid }).catch(() => {});
      installState = null;
      toast(errText(e), 'error');
    } finally {
      busy = false;
      draw();
    }
  }

  // Listen for download progress events while this page visit is active.
  let unlistenProg = null;
  listen('mod-download-progress', (ev) => {
    if (!isActive()) {
      if (unlistenProg) {
        unlistenProg();
        unlistenProg = null;
      }
      return;
    }
    const p = ev.payload;
    if (detailState && detailState.downloadingFileId === p.file_id) {
      detailState.progress = { done: p.done, total: p.total };
      const bar = el.querySelector(`[data-dl-bar="${CSS.escape(p.file_id)}"]`);
      const label = el.querySelector(`[data-dl-label="${CSS.escape(p.file_id)}"]`);
      if (bar && label) {
        const pct = p.total > 0 ? Math.min(100, Math.round((p.done / p.total) * 100)) : 0;
        bar.value = p.done;
        bar.max = Math.max(1, p.total);
        label.textContent = p.total > 0 ? t('mods.browse.downloadingPct', { pct }) : t('mods.browse.downloadingSize', { size: formatBytes(p.done) });
      }
    }
  })
    .then((fn) => {
      if (!isActive()) fn();
      else unlistenProg = fn;
    })
    .catch(() => {});

  // Native Tauri drag-and-drop listener for archives/folders dropped onto the Mods page.
  let unlistenDrop = null;
  getCurrentWebview()
    .onDragDropEvent((ev) => {
      if (!isActive()) {
        if (unlistenDrop) {
          unlistenDrop();
          unlistenDrop = null;
        }
        return;
      }
      if (dragFolder) return;
      const type = ev.payload.type;
      if (type === 'enter' || type === 'over') {
        if (!dropActive) {
          dropActive = true;
          draw();
        }
      } else if (type === 'leave') {
        if (dropActive) {
          dropActive = false;
          draw();
        }
      } else if (type === 'drop') {
        dropActive = false;
        draw();
        const first = ev.payload.paths?.[0];
        if (first) inspectPath(first);
      }
    })
    .then((fn) => {
      if (!isActive()) fn();
      else unlistenDrop = fn;
    })
    .catch(() => {});

  ctx.onLeave?.(() => {
    if (unlistenProg) {
      unlistenProg();
      unlistenProg = null;
    }
    if (unlistenDrop) {
      unlistenDrop();
      unlistenDrop = null;
    }
    clearTimeout(searchTimer);
    closeMenu();
  });

  function topLevelFolders() {
    return snap.mods.filter((m) => m.top_level).map((m) => m.folder);
  }

  function statusBadge(m) {
    if (m.sites_error) {
      return `<span class="badge danger">${icon('circle-alert')}<span>${esc(t('mods.status.invalidSites'))}</span></span>`;
    }
    if (m.switch_nso_files?.length) {
      return `<span class="badge danger">${icon('circle-alert')}<span>${esc(t('mods.status.emulatorOnly'))}</span></span>`;
    }
    if (m.needs_rebuild) {
      return `<span class="badge warn">${icon('triangle-alert')}<span>${esc(t('mods.status.needsRebuild'))}</span></span>`;
    }
    const lost = conflictCount(m.overridden_by);
    if (lost > 0) {
      return `<span class="badge warn">${icon('git-compare')}<span>${esc(t(lost === 1 ? 'mods.status.overriddenOne' : 'mods.status.overriddenMany', { count: lost }))}</span></span>`;
    }
    const won = conflictCount(m.overrides);
    if (won > 0) {
      return `<span class="badge">${icon('git-compare')}<span>${esc(t(won === 1 ? 'mods.status.overridesOne' : 'mods.status.overridesMany', { count: won }))}</span></span>`;
    }
    return '';
  }

  function typeBadges(m) {
    const out = [];
    if (m.has_romfs) out.push(`<span class="badge">${esc(t('mods.badge.romfs'))}</span>`);
    if (m.has_dll) {
      if (snap.dll_mods) {
        out.push(`<span class="badge accent">${esc(t('mods.badge.dll'))}</span>`);
      } else {
        out.push(`<span class="badge muted" title="${esc(t('mods.badge.dllOffTip'))}">${esc(t('mods.badge.dllOff'))}</span>`);
      }
    }
    if (m.has_patch) out.push(`<span class="badge">${esc(t('mods.badge.patch'))}</span>`);
    if (m.has_sites) out.push(`<span class="badge">${esc(t('mods.badge.sites'))}</span>`);
    return out.join('');
  }

  function candidateBadges(c) {
    const out = [];
    if (c.switch_nso_files?.length) {
      out.push(`<span class="badge danger">${icon('circle-alert')}<span>${esc(t('mods.status.emulatorOnly'))}</span></span>`);
    }
    if (c.has_romfs) out.push(`<span class="badge">${esc(t('mods.badge.romfs'))}</span>`);
    if (c.has_dll) out.push(`<span class="badge accent">${esc(t('mods.badge.dll'))}</span>`);
    if (c.has_patch) out.push(`<span class="badge">${esc(t('mods.badge.patch'))}</span>`);
    if (c.has_sites) out.push(`<span class="badge">${esc(t('mods.badge.sites'))}</span>`);
    return out.join('');
  }

  function conflictBoxes(m) {
    const blocks = [];
    for (const g of m.overridden_by) {
      const extra = g.total_files - g.files.length;
      blocks.push(`
        <div class="mod-conflict-box">
          <div class="mod-conflict-title warn">${esc(t('mods.conflict.overriddenBy', { mod: g.mod_name }))}</div>
          <ul class="mod-conflict-files">
            ${g.files.map((f) => `<li>${esc(f)}</li>`).join('')}
            ${extra > 0 ? `<li class="dim">${esc(t('mods.conflict.more', { count: extra }))}</li>` : ''}
          </ul>
        </div>
      `);
    }
    for (const g of m.overrides) {
      const extra = g.total_files - g.files.length;
      blocks.push(`
        <div class="mod-conflict-box">
          <div class="mod-conflict-title">${esc(t('mods.conflict.overrides', { mod: g.mod_name }))}</div>
          <ul class="mod-conflict-files">
            ${g.files.map((f) => `<li>${esc(f)}</li>`).join('')}
            ${extra > 0 ? `<li class="dim">${esc(t('mods.conflict.more', { count: extra }))}</li>` : ''}
          </ul>
        </div>
      `);
    }
    return blocks.join('');
  }

  function modCard(m, topIdx, topCount, filtering) {
    const canReorder = m.top_level && !filtering && !busy && topCount > 1;
    const canUp = canReorder && topIdx > 0;
    const canDown = canReorder && topIdx < topCount - 1;
    const filesLabel = t(m.file_count === 1 ? 'mods.details.fileOne' : 'mods.details.fileMany', { count: m.file_count });
    const sizeLabel = formatBytes(m.size_bytes);
    const metaParts = [m.version ? (m.version.startsWith('v') ? m.version : `v${m.version}`) : null, m.author ? t('mods.details.byAuthor', { author: m.author }) : null].filter(Boolean);
    const hasNsoError = Boolean(m.switch_nso_files?.length);
    const hasDetailsContent = Boolean(m.description || metaParts.length || m.sites_error || hasNsoError || m.overridden_by.length || m.overrides.length);
    const isConfirming = confirmDelete === m.folder;
    const isOpen = openDetails.has(m.folder);
    const folderNote = m.enabled ? `${m.folder}/` : `${m.folder}/ · ${t('mods.disabledTag')}`;
    const gripTitle = !m.top_level ? t('mods.reorderNestedHint') : filtering ? t('mods.reorderFilterHint') : t('mods.dragToReorder');

    return `
      <article class="mod-card ${m.enabled ? '' : 'disabled'} ${m.sites_error || hasNsoError ? 'has-error' : ''}" data-folder="${esc(m.folder)}" ${canReorder ? 'draggable="true"' : ''}>
        <div class="mod-reorder">
          <button type="button" class="mod-reorder-btn" data-move="up" data-folder="${esc(m.folder)}" aria-label="${esc(t('mods.moveUp', { name: m.name }))}" title="${esc(t('mods.moveUp', { name: m.name }))}" ${canUp ? '' : 'disabled'}>
            ${icon('chevron-up')}
          </button>
          <span class="mod-grip ${canReorder ? '' : 'disabled'}" title="${esc(gripTitle)}" aria-hidden="true">${icon('grip-vertical')}</span>
          <button type="button" class="mod-reorder-btn" data-move="down" data-folder="${esc(m.folder)}" aria-label="${esc(t('mods.moveDown', { name: m.name }))}" title="${esc(t('mods.moveDown', { name: m.name }))}" ${canDown ? '' : 'disabled'}>
            ${icon('chevron-down')}
          </button>
        </div>

        ${
          m.thumb_data_url
            ? `<img class="mod-thumb" src="${esc(m.thumb_data_url)}" alt="">`
            : `<div class="mod-thumb-placeholder" aria-hidden="true">${icon('package')}</div>`
        }

        <div class="mod-body">
          <div class="mod-top">
            <label class="mod-toggle">
              <input type="checkbox" data-toggle="${esc(m.folder)}" ${m.enabled ? 'checked' : ''} ${busy ? 'disabled' : ''}>
              <span class="mod-name" title="${esc(m.name)}">${esc(m.name)}</span>
            </label>

            <div class="mod-actions">
              ${statusBadge(m)}
              ${
                isConfirming
                  ? `<span class="mod-confirm">
                      <button type="button" class="btn sm danger" data-confirm-delete="${esc(m.folder)}" ${busy ? 'disabled' : ''}>${esc(t('mods.confirmDelete'))}</button>
                      <button type="button" class="btn sm" data-cancel-delete ${busy ? 'disabled' : ''}>${esc(t('common.cancel'))}</button>
                    </span>`
                  : `<button type="button" class="icon-btn" data-open-folder="${esc(m.folder)}" aria-label="${esc(t('mods.openModFolder'))}" title="${esc(t('mods.openModFolder'))}" ${busy ? 'disabled' : ''}>${icon('folder-open')}</button>
                     <button type="button" class="icon-btn danger" data-ask-delete="${esc(m.folder)}" aria-label="${esc(t('mods.deleteMod'))}" title="${esc(t('mods.deleteMod'))}" ${busy ? 'disabled' : ''}>${icon('trash-2')}</button>`
              }
            </div>
          </div>

          <div class="mod-badges">
            ${typeBadges(m)}
            <span class="mod-folder">${esc(folderNote)}</span>
          </div>

          <details class="mod-details" data-details="${esc(m.folder)}" ${isOpen ? 'open' : ''}>
            <summary>
              ${icon('chevron-right')}
              <span>${esc(t('mods.details.summary', { files: filesLabel, size: sizeLabel }))}</span>
            </summary>
            <div class="mod-details-body">
              ${m.sites_error ? `<div class="mod-error">${esc(m.sites_error)}</div>` : ''}
              ${hasNsoError ? `<div class="mod-error">${esc(t('mods.details.switchNsoError', { files: m.switch_nso_files.map((f) => `exefs/${f}`).join(', ') }))}</div>` : ''}
              ${m.description ? `<p>${esc(m.description)}</p>` : ''}
              ${metaParts.length ? `<p class="mono">${esc(metaParts.join(' · '))}</p>` : ''}
              ${conflictBoxes(m)}
              ${!hasDetailsContent ? `<p class="faint">${esc(t('mods.details.noExtra'))}</p>` : ''}
            </div>
          </details>
        </div>
      </article>
    `;
  }

  function browseCard(item, idx) {
    const st = installedStateFor(item);
    const sourceBadge =
      item.source === 'registry'
        ? `<span class="badge accent">${esc(t('mods.browse.sourceFeatured'))}</span>`
        : `<span class="badge">${esc(t('mods.browse.sourceGameBanana'))}</span>`;
    const stateBadge = st.updateAvailable
      ? `<span class="badge warn">${esc(t('mods.browse.updateAvailable'))}</span>`
      : st.installed
        ? `<span class="badge ok">${esc(t('mods.browse.installedBadge'))}</span>`
        : '';
    const relTime = formatRelativeDate(item.updated_at);
    return `
      <article class="browse-card">
        ${
          item.thumbnail_url
            ? `<img class="browse-thumb" src="${esc(item.thumbnail_url)}" alt="" loading="lazy">`
            : `<div class="browse-thumb-placeholder" aria-hidden="true">${icon('package')}</div>`
        }
        <div class="browse-body">
          <div>
            <div class="browse-title-row">
              <h2 title="${esc(item.name)}">${esc(item.name)}</h2>
              ${sourceBadge}
              ${stateBadge}
            </div>
            ${item.summary ? `<p class="browse-summary">${esc(item.summary)}</p>` : ''}
          </div>
          <div class="browse-foot">
            <div class="browse-meta">
              <span>${esc(item.author)}</span>
              ${item.category ? `<span>·</span><span>${esc(item.category)}</span>` : ''}
              ${relTime ? `<span>·</span><span>${esc(relTime)}</span>` : ''}
              ${item.downloads != null ? `<span>·</span><span class="browse-stat">${icon('download')}${esc(formatCount(item.downloads))}</span>` : item.views != null ? `<span>·</span><span class="browse-stat">${icon('eye')}${esc(formatCount(item.views))}</span>` : ''}
              ${item.likes != null ? `<span class="browse-stat">${icon('heart')}${esc(formatCount(item.likes))}</span>` : ''}
            </div>
            <div class="row">
              <button type="button" class="btn sm" data-browse-detail="${idx}">${esc(t('mods.browse.detailsBtn'))}</button>
              ${
                st.updateAvailable
                  ? `<button type="button" class="btn sm primary" data-browse-install="${idx}">${icon('circle-arrow-up')}${esc(t('mods.browse.updateBtn'))}</button>`
                  : !st.installed
                    ? `<button type="button" class="btn sm primary" data-browse-install="${idx}">${icon('download')}${esc(t('mods.install.confirm'))}</button>`
                    : ''
              }
            </div>
          </div>
        </div>
      </article>
    `;
  }

  function detailModalHtml() {
    if (!detailState) return '';
    const item = detailState.detail?.item || detailState.item;
    const d = detailState.detail;
    const openLabel =
      item.source === 'gamebanana' || item.page_url?.includes('gamebanana.com')
        ? t('mods.browse.openGameBanana')
        : t('mods.browse.openPage');
    const subParts = [
      item.version ? (item.version.startsWith('v') ? item.version : `v${item.version}`) : null,
      t('mods.details.byAuthor', { author: item.author }),
      item.updated_at ? t('mods.browse.updatedOn', { date: formatDate(item.updated_at) }) : null,
    ].filter(Boolean);

    return `
      <div class="modal-backdrop" id="detail-backdrop" role="dialog" aria-modal="true" aria-label="${esc(item.name)}">
        <div class="card modal detail-modal">
          <div class="detail-head">
            <div class="stack" style="gap: var(--space-1);">
              <div class="browse-title-row">
                <h2>${esc(item.name)}</h2>
                <span class="badge ${item.source === 'registry' ? 'accent' : ''}">${esc(t(item.source === 'registry' ? 'mods.browse.sourceFeatured' : 'mods.browse.sourceGameBanana'))}</span>
              </div>
              <p class="dim">${esc(subParts.join(' · '))}</p>
            </div>
            <div class="row">
              ${
                item.page_url
                  ? `<button type="button" class="btn sm" id="detail-open-url">${icon('external-link')}${esc(openLabel)}</button>`
                  : ''
              }
              <button type="button" class="icon-btn" id="detail-close" aria-label="${esc(t('mods.browse.closeModal'))}" ${detailState.downloadingFileId ? 'disabled' : ''}>${icon('x')}</button>
            </div>
          </div>

          ${
            detailState.loading
              ? `<div class="browse-loading">
                  ${icon('loader-circle', 'spin')}
                  <span class="dim">${esc(t('mods.browse.loadingDetail'))}</span>
                </div>`
              : detailState.error
                ? `<div class="banner danger">${icon('circle-x')}<span>${esc(detailState.error)}</span></div>`
                : `
                  ${
                    d.screenshots.length > 0
                      ? `<div class="detail-screenshots">
                          ${d.screenshots.slice(0, 3).map((src) => `<img src="${esc(src)}" alt="">`).join('')}
                        </div>`
                      : ''
                  }
                  ${d.description ? `<div class="detail-desc">${esc(d.description)}</div>` : ''}
                  <div class="detail-files">
                    <h3>${esc(t('mods.browse.filesHeading'))}</h3>
                    ${
                      d.files.length === 0
                        ? `<p class="dim">${esc(t('mods.browse.noFiles'))}</p>`
                        : d.files
                            .map((f, fIdx) => {
                              const isDl = detailState.downloadingFileId === f.id;
                              const prog = isDl ? detailState.progress : null;
                              const pct = prog && prog.total > 0 ? Math.min(100, Math.round((prog.done / prog.total) * 100)) : 0;
                              const meta = [formatBytes(f.size_bytes), f.added_at ? formatDate(f.added_at) : null, f.description].filter(Boolean).join(' · ');
                              return `
                                <div class="detail-file">
                                  <div class="detail-file-row">
                                    <div class="detail-file-info">
                                      <div class="detail-file-name">${esc(f.name)}</div>
                                      <div class="detail-file-meta">${esc(meta)}</div>
                                    </div>
                                    ${
                                      isDl
                                        ? `<span class="mono" data-dl-label="${esc(f.id)}">${esc(prog && prog.total > 0 ? t('mods.browse.downloadingPct', { pct }) : t('mods.browse.downloading'))}</span>`
                                        : `<button type="button" class="btn sm primary" data-dl-file="${fIdx}" ${detailState.downloadingFileId ? 'disabled' : ''}>${icon('download')}${esc(t('mods.install.confirm'))}</button>`
                                    }
                                  </div>
                                  ${
                                    isDl
                                      ? `<progress data-dl-bar="${esc(f.id)}" value="${prog?.done || 0}" max="${Math.max(1, prog?.total || 1)}"></progress>`
                                      : ''
                                  }
                                </div>
                              `;
                            })
                            .join('')
                    }
                  </div>
                `
          }
        </div>
      </div>
    `;
  }

  function existingFolderForStem(rawName) {
    const clean = rawName
      .trim()
      .replace(/^[_-]+/, '')
      .replace(/^(\d+[-_])+/, '')
      .toLowerCase();
    if (!clean) return null;
    for (const m of snap.mods) {
      if (!m.top_level) continue;
      const stem = m.folder
        .replace(/^[_-]+/, '')
        .replace(/^(\d+[-_])+/, '')
        .toLowerCase();
      if (stem === clean) return m.folder;
    }
    return null;
  }

  function installModalHtml() {
    if (!installState) return '';
    const { preview, items } = installState;
    const selectedCount = items.filter((it) => it.checked).length;
    return `
      <div class="modal-backdrop" id="install-backdrop" role="dialog" aria-modal="true" aria-label="${esc(t('mods.install.modalTitle', { source: preview.source_name }))}">
        <div class="card modal">
          <div class="card-head">
            <h2>${icon('file-plus')}${esc(t('mods.install.modalTitle', { source: preview.source_name }))}</h2>
          </div>

          ${
            preview.has_any_switch_nso
              ? `<div class="banner danger">
                  ${icon('circle-alert')}
                  <span>${esc(t('mods.install.switchNsoWarning'))}</span>
                </div>`
              : ''
          }

          ${
            preview.has_any_dll
              ? `<div class="banner warn">
                  ${icon('triangle-alert')}
                  <span>${esc(t('mods.install.dllWarning'))}</span>
                </div>`
              : ''
          }

          <div class="install-list">
            ${preview.candidates
              .map((c, idx) => {
                const it = items[idx];
                const filesLabel = t(c.file_count === 1 ? 'mods.details.fileOne' : 'mods.details.fileMany', { count: c.file_count });
                const sizeLabel = formatBytes(c.size_bytes);
                const existingMatch = existingFolderForStem(it.target_name);
                return `
                  <div class="install-item">
                    <div class="install-item-head">
                      <input type="checkbox" data-inst-check="${idx}" ${it.checked ? 'checked' : ''} ${busy ? 'disabled' : ''}>
                      <input type="text" data-inst-name="${idx}" value="${esc(it.target_name)}" aria-label="${esc(t('mods.install.folderNameLabel'))}" ${busy ? 'disabled' : ''}>
                    </div>
                    <div class="install-item-meta">
                      ${candidateBadges(c)}
                      <span>${esc(`${filesLabel} · ${sizeLabel}`)}</span>
                      ${c.version ? `<span class="mono">${esc(c.version.startsWith('v') ? c.version : `v${c.version}`)}</span>` : ''}
                      ${c.author ? `<span>${esc(t('mods.details.byAuthor', { author: c.author }))}</span>` : ''}
                    </div>
                    ${c.description ? `<p class="dim">${esc(c.description)}</p>` : ''}
                    ${
                      c.switch_nso_files?.length
                        ? `<div class="mod-error">${esc(t('mods.details.switchNsoError', { files: c.switch_nso_files.map((f) => `exefs/${f}`).join(', ') }))}</div>`
                        : ''
                    }
                    ${
                      existingMatch
                        ? `<div class="install-replace">
                            <span class="badge warn">${icon('triangle-alert')}<span>${esc(t('mods.install.alreadyInstalled', { folder: existingMatch }))}</span></span>
                            <label class="switch">
                              <input type="checkbox" data-inst-replace="${idx}" ${it.replace_existing ? 'checked' : ''} ${busy ? 'disabled' : ''}>
                              <span class="switch-label">${esc(t('mods.install.replaceExisting'))}</span>
                            </label>
                          </div>`
                        : ''
                    }
                  </div>
                `;
              })
              .join('')}
          </div>

          <div class="row between">
            <span class="dim">${esc(t(selectedCount === 1 ? 'mods.install.selectedOne' : 'mods.install.selectedMany', { count: selectedCount }))}</span>
            <div class="row">
              <button type="button" class="btn" id="inst-cancel" ${busy ? 'disabled' : ''}>${esc(t('common.cancel'))}</button>
              <button type="button" class="btn primary" id="inst-confirm" ${busy || selectedCount === 0 ? 'disabled' : ''}>
                ${icon(busy ? 'loader-circle' : 'download', busy ? 'spin' : '')}
                ${esc(t('mods.install.confirm'))}
              </button>
            </div>
          </div>
        </div>
      </div>
    `;
  }

  function installedTabHtml() {
    const q = query.trim().toLowerCase();
    const filtering = q.length > 0;
    const total = snap.mods.length;
    const enabledCount = snap.mods.filter((m) => m.enabled).length;
    const enabledEmulatorMods = snap.mods.filter((m) => m.enabled && m.switch_nso_files?.length);
    const visible = filtering
      ? snap.mods.filter((m) => m.name.toLowerCase().includes(q) || m.folder.toLowerCase().includes(q))
      : snap.mods;
    const topOrder = topLevelFolders();
    const summaryText = t(total === 1 ? 'mods.summaryOne' : 'mods.summaryMany', { total, enabled: enabledCount });

    return `
      <div class="installed-actions">
        <button type="button" class="btn primary" id="mods-install" ${busy ? 'disabled' : ''}>${icon('file-plus')}${esc(t('mods.install.button'))}</button>
        <button type="button" class="btn" id="mods-open-dir" ${busy ? 'disabled' : ''}>${icon('folder-open')}${esc(t('play.openModsFolder'))}</button>
        <button type="button" class="icon-btn" id="mods-refresh" aria-label="${esc(t('mods.refresh'))}" title="${esc(t('mods.refresh'))}" ${busy ? 'disabled' : ''}>${icon('refresh-cw', busy ? 'spin' : '')}</button>
      </div>

      ${
        enabledEmulatorMods.length > 0
          ? `<div class="banner danger" role="region" aria-label="${esc(t('mods.emulatorOnlyBannerLabel'))}">
              ${icon('circle-alert')}
              <span>${esc(t('mods.emulatorOnlyBannerBody', { mods: enabledEmulatorMods.map((m) => m.name).join(', ') }))}</span>
            </div>`
          : snap.rebuild_needed
            ? `<div class="banner warn" role="region" aria-label="${esc(t('mods.rebuildBannerLabel'))}">
                ${icon('triangle-alert')}
                <div class="banner-body">
                  <span>${esc(t('mods.rebuildBannerBody'))}</span>
                  <button type="button" class="btn primary sm" id="mods-go-rebuild">${icon('hammer')}${esc(t('mods.goToRebuild'))}</button>
                </div>
              </div>`
            : ''
      }

      ${
        total === 0
          ? `<section class="mods-empty">
              <span class="mods-empty-icon">${icon('package')}</span>
              <h2>${esc(t('mods.emptyTitle'))}</h2>
              <p>${esc(t('mods.emptyBody', { romfs: 'romfs/', exefs: 'exefs/' }))}</p>
              <div class="row wrap">
                <button type="button" class="btn primary" id="mods-empty-install" ${busy ? 'disabled' : ''}>${icon('file-plus')}${esc(t('mods.install.button'))}</button>
                <button type="button" class="btn" id="mods-empty-open" ${busy ? 'disabled' : ''}>${icon('folder-open')}${esc(t('play.openModsFolder'))}</button>
              </div>
            </section>`
          : `
            <section class="mods-toolbar">
              <div class="mods-toolbar-left">
                <span class="mods-summary">${esc(summaryText)}</span>
                <div class="mods-search">
                  ${icon('search')}
                  <input type="search" id="mods-search" value="${esc(query)}" aria-label="${esc(t('mods.filterLabel'))}" placeholder="${esc(t('mods.filterPlaceholder'))}">
                </div>
              </div>
              <label class="switch">
                <input type="checkbox" id="mods-dll-toggle" ${snap.dll_mods ? 'checked' : ''} ${busy ? 'disabled' : ''}>
                <span class="switch-label">${esc(t('mods.allowDll'))}</span>
              </label>
            </section>

            <p class="mods-hint">${esc(t('mods.loadOrderHint'))}</p>

            ${
              visible.length === 0
                ? `<div class="card"><p class="dim">${esc(t('mods.noFilterMatch'))}</p></div>`
                : `<div class="mods-list" id="mods-list">
                    ${visible.map((m) => modCard(m, topOrder.indexOf(m.folder), topOrder.length, filtering)).join('')}
                  </div>`
            }
          `
      }
    `;
  }

  function browseTabHtml() {
    return `
      <div class="banner warn" role="region" aria-label="${esc(t('mods.browse.compatLabel'))}">
        ${icon('triangle-alert')}
        <span>${esc(t('mods.browse.compatBody'))}</span>
      </div>

      <section class="browse-toolbar">
        <div class="browse-toolbar-top">
          <div class="mods-search">
            ${icon('search')}
            <input type="search" id="browse-search" value="${esc(browseQuery)}" aria-label="${esc(t('mods.browse.searchLabel'))}" placeholder="${esc(t('mods.browse.searchPlaceholder'))}">
          </div>
          <div class="browse-sort">
            <label for="browse-sort" class="dim">${esc(t('mods.browse.sortLabel'))}</label>
            <select id="browse-sort">
              <option value="popular" ${browseSort === 'popular' ? 'selected' : ''}>${esc(t('mods.browse.sortPopular'))}</option>
              <option value="updated" ${browseSort === 'updated' ? 'selected' : ''}>${esc(t('mods.browse.sortUpdated'))}</option>
              <option value="newest" ${browseSort === 'newest' ? 'selected' : ''}>${esc(t('mods.browse.sortNewest'))}</option>
              <option value="downloads" ${browseSort === 'downloads' ? 'selected' : ''}>${esc(t('mods.browse.sortDownloads'))}</option>
            </select>
          </div>
        </div>
        <div class="browse-pills" role="group" aria-label="${esc(t('mods.browse.sourceLabel'))}">
          <button type="button" class="pill" data-browse-src="all" aria-pressed="${browseSource === 'all' ? 'true' : 'false'}">${esc(t('mods.browse.sourceAll'))}</button>
          <button type="button" class="pill" data-browse-src="registry" aria-pressed="${browseSource === 'registry' ? 'true' : 'false'}">${icon('star')}${esc(t('mods.browse.sourceFeatured'))}</button>
          <button type="button" class="pill" data-browse-src="gamebanana" aria-pressed="${browseSource === 'gamebanana' ? 'true' : 'false'}">${icon('gamepad-2')}${esc(t('mods.browse.sourceGameBanana'))}</button>
        </div>
      </section>

      ${
        browseError
          ? `<div class="banner danger" role="region" aria-label="${esc(t('mods.browse.errorLabel'))}">
              ${icon('wifi-off')}
              <div class="banner-body">
                <span>${esc(t('mods.browse.errorBody'))}</span>
                <button type="button" class="btn sm" id="browse-retry">${icon('refresh-cw')}${esc(t('mods.browse.retry'))}</button>
              </div>
            </div>`
          : ''
      }

      ${
        browseLoading
          ? `<div class="browse-loading">
              <div class="browse-skel-thumb"></div>
              <div class="browse-skel-lines">
                <div class="row" style="gap: var(--space-2);">${icon('loader-circle', 'spin')}<span class="dim">${esc(t('mods.browse.fetching'))}</span></div>
                <div class="browse-skel-bar" style="width: 66%;"></div>
                <div class="browse-skel-bar" style="width: 48%;"></div>
              </div>
            </div>`
          : browseItems.length === 0 && !browseError
            ? `<div class="card"><p class="dim">${esc(t('mods.browse.empty'))}</p></div>`
            : `<div class="mods-list">
                ${browseItems.map((it, idx) => browseCard(it, idx)).join('')}
              </div>`
      }

      ${
        browseHasMore && !browseLoading
          ? `<div class="browse-load-more">
              <button type="button" class="btn" id="browse-more" ${browseLoadingMore ? 'disabled' : ''}>
                ${browseLoadingMore ? icon('loader-circle', 'spin') : ''}
                ${esc(t('mods.browse.loadMore'))}
              </button>
            </div>`
          : ''
      }
    `;
  }

  function draw() {
    if (!isActive()) return;
    closeMenu();

    const activeEl = document.activeElement;
    const focusId = activeEl?.id === 'mods-search' || activeEl?.id === 'browse-search' ? activeEl.id : null;
    const wasInstNameIdx = activeEl?.dataset?.instName ?? null;
    const selStart = focusId || wasInstNameIdx !== null ? activeEl.selectionStart : null;
    const selEnd = focusId || wasInstNameIdx !== null ? activeEl.selectionEnd : null;

    el.innerHTML = `
      <div class="page">
        <header class="stack">
          <div class="hero">
            <h1>${esc(t('mods.title'))}</h1>
            <p class="dim">${esc(activeTab === 'installed' ? t('mods.intro', { folder: 'mods/' }) : t('mods.browse.intro'))}</p>
          </div>

          <div class="tabs mods-tabs" role="tablist" aria-label="${esc(t('mods.tabsLabel'))}">
            <button type="button" role="tab" class="tab" data-mods-tab="installed" aria-selected="${activeTab === 'installed' ? 'true' : 'false'}">
              ${icon('layers')}<span>${esc(t('mods.tab.installed'))}</span>
            </button>
            <button type="button" role="tab" class="tab" data-mods-tab="browse" aria-selected="${activeTab === 'browse' ? 'true' : 'false'}">
              ${icon('globe')}<span>${esc(t('mods.tab.browse'))}</span>
            </button>
          </div>
        </header>

        ${activeTab === 'installed' ? installedTabHtml() : browseTabHtml()}
      </div>
      ${
        dropActive
          ? `<div class="mods-drop-overlay" aria-hidden="true">
              ${icon('file-plus')}
              <strong>${esc(t('mods.install.dropPrompt'))}</strong>
            </div>`
          : ''
      }
      ${detailModalHtml()}
      ${installModalHtml()}
    `;

    refreshIcons();

    if (focusId) {
      const input = el.querySelector(`#${focusId}`);
      if (input) {
        input.focus();
        if (selStart !== null && selEnd !== null) input.setSelectionRange(selStart, selEnd);
      }
    } else if (wasInstNameIdx !== null) {
      const input = el.querySelector(`[data-inst-name="${wasInstNameIdx}"]`);
      if (input) {
        input.focus();
        if (selStart !== null && selEnd !== null) input.setSelectionRange(selStart, selEnd);
      }
    } else if (detailState) {
      el.querySelector('#detail-close')?.focus();
    } else if (pendingFocusSelector) {
      const target = el.querySelector(pendingFocusSelector);
      pendingFocusSelector = null;
      target?.focus();
    }

    wire();
  }

  async function runAction(fn, okToast) {
    if (busy) return;
    busy = true;
    draw();
    try {
      const next = await fn();
      if (next) snap = next;
      if (okToast) toast(okToast, 'ok');
    } catch (e) {
      toast(errText(e), 'error');
    } finally {
      busy = false;
      draw();
    }
  }

  async function moveFolder(folder, delta) {
    const order = topLevelFolders();
    const idx = order.indexOf(folder);
    const target = idx + delta;
    if (idx < 0 || target < 0 || target >= order.length) return;
    [order[idx], order[target]] = [order[target], order[idx]];
    await runAction(() => api('reorder_mods', { folders: order }));
  }

  async function moveFolderTo(sourceFolder, targetFolder) {
    if (!sourceFolder || !targetFolder || sourceFolder === targetFolder) return;
    const order = topLevelFolders();
    const from = order.indexOf(sourceFolder);
    const to = order.indexOf(targetFolder);
    if (from < 0 || to < 0) return;
    order.splice(from, 1);
    order.splice(to, 0, sourceFolder);
    await runAction(() => api('reorder_mods', { folders: order }));
  }

  function wire() {
    el.querySelectorAll('[data-mods-tab]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const next = btn.dataset.modsTab;
        if (next === activeTab) return;
        activeTab = next;
        draw();
        if (activeTab === 'browse' && !browseLoaded && !browseLoading) {
          loadBrowse(true);
        }
      });
    });

    // Installed tab controls
    el.querySelector('#mods-install')?.addEventListener('click', (ev) => openInstallMenu(ev.currentTarget));
    el.querySelector('#mods-empty-install')?.addEventListener('click', (ev) => openInstallMenu(ev.currentTarget));

    el.querySelector('#mods-open-dir')?.addEventListener('click', () =>
      api('open_mods_dir').catch((e) => toast(errText(e), 'error')),
    );
    el.querySelector('#mods-empty-open')?.addEventListener('click', () =>
      api('open_mods_dir').catch((e) => toast(errText(e), 'error')),
    );
    el.querySelector('#mods-refresh')?.addEventListener('click', () => {
      confirmDelete = null;
      runAction(() => api('list_mods'));
    });
    el.querySelector('#mods-go-rebuild')?.addEventListener('click', () => ctx.go('play'));

    el.querySelector('#mods-search')?.addEventListener('input', (ev) => {
      query = ev.target.value;
      draw();
    });

    el.querySelector('#mods-dll-toggle')?.addEventListener('change', (ev) => {
      const enabled = ev.target.checked;
      runAction(async () => {
        await api('set_dll_mods', { enabled });
        snap.dll_mods = enabled;
        return api('list_mods');
      });
    });

    el.querySelectorAll('[data-toggle]').forEach((cb) => {
      cb.addEventListener('change', () => {
        const folder = cb.dataset.toggle;
        const enable = cb.checked;
        confirmDelete = null;
        runAction(() => api('toggle_mod', { folder, enable }));
      });
    });

    el.querySelectorAll('[data-move]').forEach((btn) => {
      btn.addEventListener('click', () => {
        confirmDelete = null;
        moveFolder(btn.dataset.folder, btn.dataset.move === 'up' ? -1 : 1);
      });
    });

    el.querySelectorAll('[data-open-folder]').forEach((btn) => {
      btn.addEventListener('click', () =>
        api('open_mod_dir', { folder: btn.dataset.openFolder }).catch((e) => toast(errText(e), 'error')),
      );
    });

    el.querySelectorAll('[data-ask-delete]').forEach((btn) => {
      btn.addEventListener('click', () => {
        confirmDelete = btn.dataset.askDelete;
        draw();
      });
    });

    el.querySelectorAll('[data-cancel-delete]').forEach((btn) => {
      btn.addEventListener('click', () => {
        confirmDelete = null;
        draw();
      });
    });

    el.querySelectorAll('[data-confirm-delete]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const folder = btn.dataset.confirmDelete;
        confirmDelete = null;
        openDetails.delete(folder);
        runAction(() => api('delete_mod', { folder }), t('mods.deletedToast'));
      });
    });

    el.querySelectorAll('[data-details]').forEach((det) => {
      det.addEventListener('toggle', () => {
        if (det.open) openDetails.add(det.dataset.details);
        else openDetails.delete(det.dataset.details);
      });
    });

    // Browse tab controls
    el.querySelector('#browse-search')?.addEventListener('input', (ev) => {
      browseQuery = ev.target.value;
      browseLoaded = false;
      clearTimeout(searchTimer);
      searchTimer = setTimeout(() => {
        if (isActive() && activeTab === 'browse') loadBrowse(true);
      }, 350);
    });
    el.querySelector('#browse-search')?.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter') {
        clearTimeout(searchTimer);
        loadBrowse(true);
      }
    });
    el.querySelector('#browse-sort')?.addEventListener('change', (ev) => {
      browseSort = ev.target.value;
      loadBrowse(true);
    });
    el.querySelectorAll('[data-browse-src]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const src = btn.dataset.browseSrc;
        if (src === browseSource) return;
        browseSource = src;
        loadBrowse(true);
      });
    });
    el.querySelector('#browse-retry')?.addEventListener('click', () => {
      if (browseItems.length === 0) loadBrowse(true);
      else loadBrowse(false, browseRetryPage ?? browsePage);
    });
    el.querySelector('#browse-more')?.addEventListener('click', () => loadBrowse(false));
    el.querySelectorAll('[data-browse-detail]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const idx = Number(btn.dataset.browseDetail);
        const item = browseItems[idx];
        if (item) openModDetail(item, false, `[data-browse-detail="${idx}"]`);
      });
    });
    el.querySelectorAll('[data-browse-install]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const idx = Number(btn.dataset.browseInstall);
        const item = browseItems[idx];
        if (item) openModDetail(item, true, `[data-browse-install="${idx}"]`);
      });
    });

    // Detail modal controls
    el.querySelector('#detail-close')?.addEventListener('click', () => closeDetailModal());
    el.querySelector('#detail-backdrop')?.addEventListener('click', (ev) => {
      if (ev.target.id === 'detail-backdrop') closeDetailModal();
    });
    el.querySelector('#detail-backdrop')?.addEventListener('keydown', (ev) => {
      if (ev.key === 'Escape') {
        ev.preventDefault();
        closeDetailModal();
      }
    });
    el.querySelector('#detail-open-url')?.addEventListener('click', () => {
      const url = detailState?.detail?.item?.page_url || detailState?.item?.page_url;
      if (url) api('open_external_url', { url }).catch((e) => toast(errText(e), 'error'));
    });
    el.querySelectorAll('[data-dl-file]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const file = detailState?.detail?.files?.[Number(btn.dataset.dlFile)];
        if (file) startRemoteDownload(file);
      });
    });

    // Install modal controls
    el.querySelector('#inst-cancel')?.addEventListener('click', () => closeInstallModal(true));
    el.querySelector('#inst-confirm')?.addEventListener('click', () => confirmInstall());
    el.querySelector('#install-backdrop')?.addEventListener('click', (ev) => {
      if (ev.target.id === 'install-backdrop' && !busy) closeInstallModal(true);
    });
    el.querySelectorAll('[data-inst-check]').forEach((cb) => {
      cb.addEventListener('change', () => {
        const idx = Number(cb.dataset.instCheck);
        if (installState?.items[idx]) {
          installState.items[idx].checked = cb.checked;
          draw();
        }
      });
    });
    el.querySelectorAll('[data-inst-name]').forEach((input) => {
      input.addEventListener('input', () => {
        const idx = Number(input.dataset.instName);
        if (installState?.items[idx]) {
          const prevMatch = existingFolderForStem(installState.items[idx].target_name);
          installState.items[idx].target_name = input.value;
          const nextMatch = existingFolderForStem(input.value);
          if (nextMatch !== prevMatch) {
            installState.items[idx].replace_existing = Boolean(nextMatch);
            draw();
          }
        }
      });
    });
    el.querySelectorAll('[data-inst-replace]').forEach((cb) => {
      cb.addEventListener('change', () => {
        const idx = Number(cb.dataset.instReplace);
        if (installState?.items[idx]) {
          installState.items[idx].replace_existing = cb.checked;
        }
      });
    });

    // Drag-and-drop reordering for top-level cards (only active when not filtering).
    el.querySelectorAll('.mod-card[draggable="true"]').forEach((card) => {
      card.addEventListener('dragstart', (ev) => {
        dragFolder = card.dataset.folder;
        card.classList.add('dragging');
        ev.dataTransfer.effectAllowed = 'move';
        ev.dataTransfer.setData('text/plain', dragFolder);
      });
      card.addEventListener('dragend', () => {
        dragFolder = null;
        el.querySelectorAll('.mod-card.dragging, .mod-card.drag-over').forEach((c) => c.classList.remove('dragging', 'drag-over'));
      });
      card.addEventListener('dragover', (ev) => {
        if (!dragFolder || dragFolder === card.dataset.folder) return;
        ev.preventDefault();
        ev.dataTransfer.dropEffect = 'move';
        card.classList.add('drag-over');
      });
      card.addEventListener('dragleave', () => card.classList.remove('drag-over'));
      card.addEventListener('drop', (ev) => {
        ev.preventDefault();
        card.classList.remove('drag-over');
        const src = dragFolder;
        const dst = card.dataset.folder;
        dragFolder = null;
        if (src && dst && src !== dst) moveFolderTo(src, dst);
      });
    });
  }

  ctx.onLanguage(draw);
  draw();
}
