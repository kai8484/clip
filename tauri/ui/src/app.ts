import { currentWindow, invoke, listen } from './tauri'
import { $, q, S } from './state'
import { wireConfirmDialog } from './confirm'
import { wireRenameDialog, openDeleteModal, openRenameModal } from './modals'
import {
  clearClipSelection,
  isShareConfigured,
  observePendingPreviews,
  refreshClips,
  renderClipsGallery,
  resetClipsView,
  setClipShareState,
  shareConfigKey,
  updateCardSelectionUI,
} from './clips'
import {
  cancelCapture,
  hasPendingConfigCommit,
  isAnySliderDragging,
  renderConfig,
  renderHotkey,
  wireSettings,
} from './settings'
import { ensureMicsLoaded } from './mics'
import { renderR2, refreshR2Stats, wireCloudflare } from './cloudflare'
import { renderState, wireStatusbar } from './statusbar'
import { installWizardOpen, renderUpdateUI, wireUpdates } from './updates'
import type {
  Clip,
  ClipConfig,
  RecorderState,
  SetupState,
  UpdateStatus,
} from './types'

const nextPaint = () =>
  new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r())))

// The window is created hidden and only revealed once the first fit settled. Every fit before
// that point must be instant: animating a window nobody can see only causes visible jitter.
let windowRevealed = false

async function revealMainWindow() {
  windowRevealed = true
  await invoke('reveal_main_window').catch(() => {})
}

function measureTargetWindowHeight(): number | null {
  const shell = q('.app-shell')
  const titlebar = q('.titlebar')
  const clipsToolbar = $('clips-toolbar')
  const contentScroll = q('.content-scroll')
  const activePage = $(`page-${S.activeTab}`) ?? q('[data-slot="tabs-panel"][data-selected]')
  if (!shell || !titlebar || !contentScroll || !activePage) return null

  const csStyle = getComputedStyle(contentScroll)
  const shellStyle = getComputedStyle(shell)
  const padY = parseFloat(csStyle.paddingTop) + parseFloat(csStyle.paddingBottom)
  const borderY = parseFloat(shellStyle.borderTopWidth) + parseFloat(shellStyle.borderBottomWidth)
  const pageH = activePage.getBoundingClientRect().height
  const toolbarH = clipsToolbar ? clipsToolbar.getBoundingClientRect().height : 0
  const chromeH = titlebar.getBoundingClientRect().height + toolbarH

  const raw = Math.ceil(chromeH + borderY + padY + pageH)
  // The first-run wizard is a fixed overlay: make sure its card is never vertically clipped.
  if (installWizardOpen()) {
    const card = q('#modal-install .modal-card')
    if (card) return Math.max(raw, Math.ceil(card.getBoundingClientRect().height + 64))
  }
  if (activePage.id === 'page-clips') {
    return Math.min(Math.max(raw, 280), 621)
  }
  return raw
}

async function syncWindowHeight(animate?: boolean) {
  if (!S.uiReady) return
  const animateNow = Boolean(animate) && windowRevealed
  // Until the first list_clips resolves the Clips page is still empty, so fitting it would
  // shrink the window to the empty-state height right before the gallery arrives.
  if (S.activeTab === 'clips' && !S.clipsLoadedOnce && !installWizardOpen()) return
  const targetHeight = measureTargetWindowHeight()
  if (!targetHeight) return
  if (Math.abs(window.innerHeight - targetHeight) <= 1) return
  // An animated fit reports intermediate heights while it runs; re-measuring must not restart
  // it when the target has not changed.
  if (targetHeight === S.activeFitHeight) return

  S.activeFitHeight = targetHeight
  const token = ++S.resizeToken
  const contentScroll = q('.content-scroll')
  if (animateNow && contentScroll) contentScroll.classList.add('is-animating-height')
  try {
    await invoke('fit_window_height', {
      height: targetHeight,
      animate: animateNow,
      // Startup fits happen while the window is still hidden, so they must not be persisted.
      rememberHeight: S.activeTab === 'clips' && !installWizardOpen(),
    })
  } catch {
  } finally {
    if (token === S.resizeToken) {
      S.activeFitHeight = null
      if (contentScroll) contentScroll.classList.remove('is-animating-height')
    }
  }
}

// Cards inserted right before a measurement may not have been laid out yet, so re-measure once
// after paint. syncWindowHeight refuses to refit the height already being animated to, so this
// only corrects a genuinely changed target and never restarts an accurate fit.
function verifyClipsWindowHeight() {
  const token = ++S.heightVerifyToken
  requestAnimationFrame(() => {
    requestAnimationFrame(() => {
      if (token !== S.heightVerifyToken || S.activeTab !== 'clips' || !S.clipsLoadedOnce) return
      void syncWindowHeight(true)
    })
  })
}

async function switchTab(name: 'clips' | 'settings' | 'cloudflare') {
  S.activeTab = name
  const targetPage = $(`page-${name}`)
  if (targetPage) {
    targetPage.classList.add('is-tab-entering')
    requestAnimationFrame(() => {
      requestAnimationFrame(() => {
        targetPage.classList.remove('is-tab-entering')
      })
    })
  }
  $('clips-toolbar').classList.toggle('is-hidden', name !== 'clips')
  q('.content-scroll')?.classList.toggle('is-clips-tab', name === 'clips')

  if (S.capturingHotkey) void cancelCapture()

  if (name === 'clips') {
    const curDir = S.cfg ? S.cfg.output_dir : null
    if (S.clipsLoadedDir !== curDir) {
      resetClipsView()
    }
    if (!S.clipsLoadedOnce) {
      await refreshClips()
      return
    }
    observePendingPreviews()
    requestAnimationFrame(() => void syncWindowHeight(true))
    void refreshClips({ silent: true })
    return
  }
  if (name === 'settings') {
    // Device enumeration is only needed once the mic picker is visible.
    if (S.cfg?.mic_audio && !S.micsLoaded) void ensureMicsLoaded()
  }
  if (name === 'cloudflare') {
    renderR2()
    // `renderConfig` skips the usage call while this tab is hidden, so catch up here.
    if (isShareConfigured() && S.renderedStatsKey !== shareConfigKey()) {
      S.renderedStatsKey = shareConfigKey()
      void refreshR2Stats({ silent: true })
    }
  }
  requestAnimationFrame(() => void syncWindowHeight(true))
}

function anyModalOpen(): boolean {
  return Boolean(
    q(
      '[data-slot="dialog-content"][data-open], [data-slot="alert-dialog-content"][data-open], [data-slot="menu-content"][data-open], [data-slot="select-content"][data-open]',
    ),
  )
}

async function syncMaximizedState() {
  try {
    const max = Boolean(await currentWindow().isMaximized())
    const shell = q('.app-shell')
    if (shell) shell.classList.toggle('is-maximized', max)
    if (S.wasMaximized && !max) {
      void syncWindowHeight(false)
    }
    S.wasMaximized = max
  } catch {}
}

function bindEvents() {
  // Window controls (titlebar drag handled by data-tauri-drag-region)
  $('win-min').addEventListener('action', () => void currentWindow().minimize())
  $('win-close').addEventListener('action', () => void currentWindow().close())

  // Tabs
  $('main-tabs').addEventListener('valuechange', (e) => {
    const { value } = (e as CustomEvent<{ value: string | null }>).detail
    if (value) void switchTab(value as 'clips' | 'settings' | 'cloudflare')
  })

  // Clips gallery toolbar
  $('btn-clips-select').addEventListener('action', () => {
    S.selectMode = true
    updateCardSelectionUI()
  })
  $('btn-clips-cancel-select').addEventListener('action', clearClipSelection)
  $('btn-clips-select-all').addEventListener('action', () => {
    if (S.clips.length === 0) return
    if (S.selectedClipPaths.size === S.clips.length) {
      S.selectedClipPaths.clear()
    } else {
      S.clips.forEach((c) => S.selectedClipPaths.add(c.path))
    }
    updateCardSelectionUI()
  })
  $('btn-clips-delete-bulk').addEventListener('action', () => {
    const list = S.clips.filter((c) => S.selectedClipPaths.has(c.path)).map((c) => c.path)
    openDeleteModal(list)
  })
  const openFolder = () => void invoke('open_folder')
  $('btn-clips-open-folder').addEventListener('action', openFolder)
  $('btn-clips-empty-folder').addEventListener('action', openFolder)
  $('clips-grid').addEventListener('click', (e) => {
    if (e.target === $('clips-grid') && !S.selectMode) {
      clearClipSelection()
    }
  })

  window.addEventListener('keydown', (e) => {
    if (S.capturingHotkey) {
      e.preventDefault()
      return
    }
    if (e.key === 'Escape') {
      // The install wizard has no cancel path: installing or Exit are the only ways out.
      if (installWizardOpen()) {
        e.preventDefault()
        return
      }
      if (anyModalOpen()) return
      if (
        S.activeTab === 'clips' &&
        (S.selectMode || S.selectedClipPaths.size > 0)
      ) {
        clearClipSelection()
      }
      return
    }
    if (anyModalOpen()) return
    const tag = document.activeElement?.tagName ?? ''
    if (tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA') return

    if (S.activeTab === 'clips') {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'a') {
        e.preventDefault()
        if (S.clips.length > 0) {
          S.selectMode = true
          S.clips.forEach((c) => S.selectedClipPaths.add(c.path))
          updateCardSelectionUI()
        }
      } else if (e.key === 'Delete' && S.selectedClipPaths.size > 0) {
        e.preventDefault()
        const list = S.clips.filter((c) => S.selectedClipPaths.has(c.path)).map((c) => c.path)
        openDeleteModal(list)
      } else if (e.key === 'F2' && S.selectedClipPaths.size === 1) {
        e.preventDefault()
        const targetPath = Array.from(S.selectedClipPaths)[0]
        const clip = S.clips.find((c) => c.path === targetPath)
        if (clip) openRenameModal(clip)
      }
    }
  })

  // Refresh clip count (and clips gallery when open) on focus
  window.addEventListener('focus', async () => {
    // Closing the folder picker returns focus mid-wizard; refreshing there fights the modal.
    if (installWizardOpen()) return
    if (S.activeTab === 'clips') {
      // The gallery scan already refreshes the cached count in Rust, so no extra
      // `recorder_state` (whole-folder rescan + registry read) is needed on the clips tab.
      await refreshClips({ silent: true })
      if (S.recState) {
        S.recState.clips_count = S.clips.length
        renderState()
      }
      return
    }
    try {
      S.recState = await invoke<RecorderState>('recorder_state')
      renderState()
    } catch {}
  })

  window.addEventListener('ui:sync-height', (e) => {
    void syncWindowHeight(Boolean((e as CustomEvent).detail))
  })
  window.addEventListener('clipsgallery:rendered', () => {
    void syncWindowHeight(true)
    verifyClipsWindowHeight()
  })

  void currentWindow().onResized(syncMaximizedState)
  void syncMaximizedState()

  void listen('state-changed', (payload) => {
    S.recState = payload as RecorderState
    if (S.cfg && S.recState) {
      (S.cfg as unknown as { enabled?: boolean }).enabled = S.recState.enabled
    }
    renderState()
  })

  void listen('clips-changed', () => {
    if (S.activeTab === 'clips') {
      void refreshClips({ silent: true })
    } else {
      S.clipsLoadedOnce = false
    }
  })

  void listen('config-changed', (payload) => {
    if (isAnySliderDragging() || hasPendingConfigCommit()) return
    const prevDir = S.cfg ? S.cfg.output_dir : null
    S.cfg = payload as ClipConfig
    renderConfig()
    if (S.cfg && S.cfg.output_dir !== prevDir) {
      resetClipsView()
      if (S.activeTab === 'clips') {
        void refreshClips({ silent: true })
      }
    }
  })

  void listen('clip-upload-state', (payload) => {
    const p = (payload || {}) as { path?: string; uploading?: boolean; uploaded_url?: string }
    if (!p.path) return
    setClipShareState(p.path, {
      uploading: Boolean(p.uploading),
      uploadedUrl: p.uploaded_url ? p.uploaded_url : undefined,
    })
    // A finished upload changes bucket usage; keep the Cloudflare storage numbers honest.
    if (!p.uploading && p.uploaded_url && isShareConfigured()) {
      void refreshR2Stats({ silent: true })
    }
  })

  void listen('update-status', (payload) => {
    S.updateStatus = payload as UpdateStatus
    renderUpdateUI()
  })

  void listen('hotkey-captured', (payload) => {
    const p = (payload || {}) as { cancelled?: boolean; note?: string }
    S.capturingHotkey = false
    renderHotkey()
    if (!p.cancelled && p.note) {
      const note = $('hotkey-note')
      note.textContent = p.note
      note.classList.remove('is-hidden')
      void syncWindowHeight(true)
    }
  })
}

function setInstallBusy(busy: boolean) {
  S.installing = busy
  type Btn = HTMLElement & { disabled: boolean }
  const confirm = $('btn-install-confirm') as Btn
  const browse = $('btn-install-browse') as Btn
  const exit = $('btn-install-exit') as Btn
  confirm.disabled = busy
  browse.disabled = busy
  exit.disabled = busy
  confirm.querySelector('button')!.textContent = busy ? 'Installing…' : 'Install'
  ;((document.getElementById('inp-install-dir') as HTMLInputElement).disabled = busy)
  const chk = (id: string) => ($(id) as unknown as { disabled: boolean })
  chk('chk-install-shortcut').disabled = busy
  chk('chk-install-autostart').disabled = busy
}

function setInstallError(message: string) {
  const el = $('install-error')
  el.textContent = message || ''
  el.classList.toggle('is-hidden', !message)
  void syncWindowHeight(false)
}

function openInstallWizard(state: SetupState | null) {
  S.setupState = state || null
  ;((document.getElementById('inp-install-dir') as HTMLInputElement).value =
    (state && state.default_install_dir) || '')
  ;(($('chk-install-shortcut') as unknown as { checked: boolean }).checked = true)
  ;(($('chk-install-autostart') as unknown as { checked: boolean }).checked = true)
  setInstallBusy(false)
  // Nothing is recorded yet, so the background status bar must not claim otherwise.
  $('status-text').textContent = 'Setup required'
  $('status-dot').classList.add('is-muted')
  $('status-toggle-wrap').classList.add('is-hidden')
  ;(($('modal-install') as unknown as { open: boolean }).open = true)
  setInstallError('')
  // The pill must never sit over the wizard.
  renderUpdateUI()
  requestAnimationFrame(() => {
    void (async () => {
      // Settle the wizard height instantly while the window is still hidden, then reveal.
      await nextPaint()
      await syncWindowHeight(false)
      await revealMainWindow()
      const inp = document.getElementById('inp-install-dir') as HTMLInputElement
      inp.focus()
      inp.select()
    })()
  })
}

function closeInstallWizard() {
  ;(($('modal-install') as unknown as { open: boolean }).open = false)
  renderUpdateUI()
  void syncWindowHeight(true)
}

async function browseInstallFolder() {
  if (S.installing) return
  const input = document.getElementById('inp-install-dir') as HTMLInputElement
  const current = input.value.trim() || (S.setupState && S.setupState.default_install_dir) || ''
  try {
    const picked = await invoke<string>('pick_install_folder', { current })
    if (picked) {
      input.value = picked
      setInstallError('')
    }
  } catch (e) {
    setInstallError(String(e))
  }
}

async function reloadAfterInstall() {
  try {
    const [loadedCfg, loadedState, loadedClips] = await Promise.all([
      invoke<ClipConfig>('get_config'),
      invoke<RecorderState>('recorder_state'),
      invoke<Clip[]>('list_clips').catch(() => null),
    ])
    S.cfg = loadedCfg
    S.recState = loadedState
    renderConfig()
    renderState()
    invoke<UpdateStatus>('get_update_status')
      .then((status) => {
        if (status) S.updateStatus = status
        renderUpdateUI()
      })
      .catch(() => {})

    S.clips = Array.isArray(loadedClips) ? loadedClips : []
    S.clipsLoadedOnce = true
    S.clipsLoadedDir = S.cfg ? S.cfg.output_dir : null
    renderClipsGallery()
  } catch (e) {
    console.error(e)
  }
  await syncWindowHeight(true)
  verifyClipsWindowHeight()
}

async function submitInstall() {
  if (S.installing) return
  const input = document.getElementById('inp-install-dir') as HTMLInputElement
  const installDir = input.value.trim()
  if (!installDir) {
    setInstallError('Choose a folder to install clip.')
    return
  }
  setInstallError('')
  setInstallBusy(true)
  try {
    const res = await invoke<{ install_dir: string; relaunched?: boolean }>('install_app', {
      installDir,
      createShortcut: ($('chk-install-shortcut') as unknown as { checked: boolean }).checked,
      startWithWindows: ($('chk-install-autostart') as unknown as { checked: boolean }).checked,
    })
    if (!res || res.relaunched !== false) {
      // The installed copy is starting and this process exits; keep the wizard in its busy state.
      return
    }
    input.value = res.install_dir || installDir
    if (S.setupState) S.setupState = { ...S.setupState, needs_setup: false }
    closeInstallWizard()
    await reloadAfterInstall()
  } catch (e) {
    setInstallBusy(false)
    setInstallError(String(e))
  }
}

function wireInstallWizard() {
  $('btn-install-browse').addEventListener('action', browseInstallFolder)
  $('btn-install-exit').addEventListener('action', () => void invoke('quit_app'))
  $('btn-install-confirm').addEventListener('action', submitInstall)
  document.getElementById('inp-install-dir')?.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault()
      void submitInstall()
    }
  })
}

export async function init() {
  windowRevealed = false
  bindEvents()
  wireSettings()
  wireStatusbar()
  wireUpdates()
  wireCloudflare()
  wireConfirmDialog()
  wireRenameDialog()
  wireInstallWizard()

  // First run (no data\\config.json next to clip.exe): the install wizard takes over the whole
  // window; nothing is loaded, recorded or written until the user installs.
  try {
    const setup = await invoke<SetupState>('get_setup_state')
    if (setup && setup.needs_setup) {
      S.uiReady = true
      openInstallWizard(setup)
      return
    }
  } catch {}

  let clipsError: unknown = null
  try {
    const [loadedCfg, loadedState, loadedClips] = await Promise.all([
      invoke<ClipConfig>('get_config'),
      invoke<RecorderState>('recorder_state'),
      // A failing gallery must not stop the config and recorder state from initializing.
      invoke<Clip[]>('list_clips').catch((e) => {
        clipsError = e
        return null
      }),
    ])

    S.cfg = loadedCfg
    S.recState = loadedState

    renderConfig()
    renderState()
    invoke<UpdateStatus>('get_update_status')
      .then((status) => {
        if (status) S.updateStatus = status
        renderUpdateUI()
      })
      .catch(() => {})

    // Clips is the start tab, so its gallery is populated before the first height fit.
    S.clips = Array.isArray(loadedClips) ? loadedClips : []
    S.clipsLoadedOnce = true
    S.clipsLoadedDir = S.cfg.output_dir
    renderClipsGallery()
    if (clipsError) {
      console.error(clipsError)
    }

    S.uiReady = true
    await syncWindowHeight(false)
    // Re-verify after layout while the window is still hidden; an animated fit here would
    // jitter a window the user cannot even see yet.
    await nextPaint()
    await syncWindowHeight(false)
    await revealMainWindow()
  } catch (e) {
    console.error(e)
  }
}
