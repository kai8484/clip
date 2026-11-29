import { invoke } from './tauri'
import { $, S, isOwnRender } from './state'
import { fmtSecs } from './format'
import { showToast } from './toasts'
import { openQuitConfirm } from './modals'
import { ensureMicsLoaded, renderMicList, loadMics } from './mics'
import {
  clearClipSelection,
  isShareConfigured,
  refreshAllCardShareUI,
  refreshClips,
  resetClipsView,
  shareConfigKey,
} from './clips'
import { refreshR2Stats, renderR2 } from './cloudflare'
import { renderState } from './statusbar'
import type { ClipConfig, RecorderState } from './types'

let saveTimer: ReturnType<typeof setTimeout> | null = null
let committingCount = 0
let configEpoch = 0

export function commitConfigNow(): Promise<void> {
  return new Promise<void>((resolve) => {
    if (saveTimer) {
      clearTimeout(saveTimer)
      saveTimer = null
    }
    if (!S.cfg) {
      resolve()
      return
    }
    const epoch = configEpoch
    committingCount++
    invoke<ClipConfig>('set_config', { cfg: S.cfg })
      .then((saved) => {
        if (configEpoch === epoch) S.cfg = saved
      })
      .catch((e) => {
        showToast('error', 'Save failed', String(e))
      })
      .finally(() => {
        committingCount = Math.max(0, committingCount - 1)
        resolve()
      })
  })
}

export function scheduleConfigCommit() {
  if (saveTimer) clearTimeout(saveTimer)
  saveTimer = setTimeout(() => {
    saveTimer = null
    void commitConfigNow()
  }, 250)
}

export function hasPendingConfigCommit(): boolean {
  return saveTimer != null || committingCount > 0
}

export function isAnySliderDragging(): boolean {
  return Boolean(document.querySelector('[data-slot="slider"][data-dragging]'))
}

export function estimateClipSizeText(c: ClipConfig | null): string {
  if (!c) return '—'
  const hasAudio = Boolean(c.game_audio || c.desktop_audio || c.mic_audio)
  const audioMbps = hasAudio ? 0.192 : 0
  const totalMb = ((c.bitrate_mbps + audioMbps) * c.seconds) / 8
  if (totalMb >= 1024) return `~${(totalMb / 1024).toFixed(2)} GB`
  if (totalMb >= 100) return `~${Math.round(totalMb)} MB`
  return `~${totalMb.toFixed(1)} MB`
}

export function renderEstimatedSize() {
  const el = $('val-est-size')
  if (el) el.textContent = estimateClipSizeText(S.cfg)
}

export function renderHotkey() {
  const host = $('btn-hotkey')
  if (!host) return
  const btn = host.querySelector('button')!
  const hint = $('hotkey-hint')
  if (S.capturingHotkey) {
    btn.textContent = 'Press…'
    $('btn-hotkey').classList.add('is-waiting')
    hint.classList.remove('is-hidden')
  } else {
    btn.textContent = S.recState && S.recState.hotkey_label ? S.recState.hotkey_label : 'F9'
    $('btn-hotkey').classList.remove('is-waiting')
    hint.classList.add('is-hidden')
  }
}

export async function cancelCapture() {
  S.capturingHotkey = false
  renderHotkey()
  try {
    await invoke('cancel_hotkey_capture')
  } catch {}
}

function wireSlider(
  id: string,
  set: (v: number) => void,
  onChange: (v: number) => void,
  format?: Intl.NumberFormatOptions | ((value: number) => string),
) {
  const el = $(id) as HTMLElement & {
    value: number
    format?: Intl.NumberFormatOptions | ((value: number) => string)
  }
  if (format) el.format = format
  el.addEventListener('valuechange', (e) => {
    const { value } = (e as CustomEvent<{ value: number; reason: string; source?: string }>).detail
    if (isOwnRender((e as CustomEvent).detail) || !S.cfg) return
    configEpoch++
    set(value)
    onChange(value)
    scheduleConfigCommit()
  })
  el.addEventListener('valuecommit', () => {
    void commitConfigNow()
  })
  return el
}

const PERCENT: (v: number) => string = (v) => `${v} %`

export function wireSettings() {
  wireSlider(
    'slider-seconds',
    (v) => {
      if (S.cfg) S.cfg.seconds = v
    },
    () => renderEstimatedSize(),
    fmtSecs,
  )
  wireSlider(
    'slider-bitrate',
    (v) => {
      if (S.cfg) S.cfg.bitrate_mbps = v
    },
    () => renderEstimatedSize(),
    (v) => `${v} Mbps`,
  )
  wireSlider(
    'slider-game-vol',
    (v) => {
      if (S.cfg) S.cfg.game_volume = v
    },
    () => {},
    PERCENT,
  )
  wireSlider(
    'slider-desktop-vol',
    (v) => {
      if (S.cfg) S.cfg.desktop_volume = v
    },
    () => {},
    PERCENT,
  )
  wireSlider(
    'slider-mic-vol',
    (v) => {
      if (S.cfg) S.cfg.mic_volume = v
    },
    () => {},
    PERCENT,
  )
  wireSlider(
    'slider-sound-vol',
    (v) => {
      if (S.cfg) S.cfg.sound_volume = v
    },
    () => {},
    PERCENT,
  )

  const wireSegmented = (id: string, apply: (v: string) => void, changed?: () => void) => {
    const el = $(id)
    el.addEventListener('valuechange', (e) => {
      const { value } = (e as CustomEvent<{ value: string | null; reason: string; source?: string }>).detail
      if (isOwnRender((e as CustomEvent).detail) || value == null || !S.cfg) return
      configEpoch++
      apply(value)
      changed?.()
      renderEstimatedSize()
      void commitConfigNow()
    })
  }
  wireSegmented('seg-fps', (v) => {
    if (S.cfg) S.cfg.fps = Number(v)
  })
  wireSegmented('seg-res', (v) => {
    if (S.cfg) S.cfg.max_height = Number(v)
  })
  wireSegmented('seg-codec', (v) => {
    if (S.cfg) S.cfg.codec = v as ClipConfig['codec']
  })
  wireSegmented('seg-capture', (v) => {
    if (S.cfg) S.cfg.capture_mode = v as ClipConfig['capture_mode']
  })

  const wireSwitch = (
    id: string,
    apply: (checked: boolean) => void,
    after?: (checked: boolean) => Promise<void> | void,
  ) => {
    const el = $(id)
    el.addEventListener('checkedchange', async (e) => {
      const { value } = (e as CustomEvent<{ value: boolean; reason: string; source?: string }>).detail
      if (isOwnRender((e as CustomEvent).detail) || !S.cfg) return
      configEpoch++
      apply(value)
      if (after) await after(value)
      void commitConfigNow()
      renderConfig()
    })
  }
  wireSwitch('chk-game-audio', (v) => {
    if (S.cfg) S.cfg.game_audio = v
  })
  wireSwitch('chk-desktop-audio', (v) => {
    if (S.cfg) S.cfg.desktop_audio = v
  })
  wireSwitch(
    'chk-mic-audio',
    (v) => {
      if (S.cfg) S.cfg.mic_audio = v
    },
    async (v) => {
      if (v && !S.micsLoaded) await ensureMicsLoaded()
    },
  )
  wireSwitch('chk-sound-on-save', (v) => {
    if (S.cfg) S.cfg.sound_on_save = v
  })

  $('chk-autostart').addEventListener('checkedchange', async (e) => {
    const { value } = (e as CustomEvent<{ value: boolean; reason: string; source?: string }>).detail
    if (isOwnRender((e as CustomEvent).detail)) return
    try {
      const enabled = await invoke<boolean>('set_autostart', { on: value })
      ;($ as unknown as (id: string) => { checked: boolean })('chk-autostart').checked = Boolean(enabled)
    } catch {
      ;($('chk-autostart') as unknown as { checked: boolean }).checked = Boolean(
        S.recState && S.recState.autostart,
      )
    }
  })

  // Hotkey capture
  const startHotkeyCapture = async () => {
    if (S.capturingHotkey) return
    S.capturingHotkey = true
    $('hotkey-note').classList.add('is-hidden')
    window.dispatchEvent(new CustomEvent('ui:sync-height', { detail: true }))
    renderHotkey()
    await invoke('begin_hotkey_capture')
  }
  $('btn-hotkey').addEventListener('action', startHotkeyCapture)

  // Folder picker
  $('btn-change-folder').addEventListener('action', async () => {
    try {
      const updated = await invoke<ClipConfig>('pick_folder')
      if (updated) {
        const changed = !S.cfg || S.cfg.output_dir !== updated.output_dir
        S.cfg = updated
        if (changed) {
          resetClipsView()
          clearClipSelection()
        }
        renderConfig()
        S.recState = await invoke<RecorderState>('recorder_state')
        renderState()
        if (changed && S.activeTab === 'clips') {
          await refreshClips({ silent: true })
        }
      }
    } catch (e) {
      showToast('error', 'Folder error', String(e))
    }
  })

  // Mic device picker & refresh
  $('sel-mic-device').addEventListener('valuechange', async (e) => {
    const { value } = (e as CustomEvent<{ value: string | null; reason: string; source?: string }>).detail
    if (isOwnRender((e as CustomEvent).detail) || !S.cfg) return
    try {
      S.cfg = await invoke<ClipConfig>('set_mic_device', { deviceId: value ?? '' })
    } catch (err) {
      showToast('error', "Couldn't set input device", String(err))
    }
    renderConfig()
  })
  $('btn-refresh-mics').addEventListener('action', async () => {
    await loadMics()
    renderMicList()
  })

  // Sound
  $('btn-test-sound').addEventListener('action', () => {
    void invoke('test_sound', { volume: S.cfg ? Number(S.cfg.sound_volume ?? 100) : 100 })
  })

  // Quit confirmation
  $('btn-quit').addEventListener('action', () => {
    void openQuitConfirm()
  })

  // Clip sharing settings
  const urlInp = document.getElementById('inp-share-url') as HTMLInputElement
  urlInp.addEventListener('input', () => {
    if (!S.cfg) return
    configEpoch++
    S.cfg.share_url = urlInp.value.trim()
    scheduleConfigCommit()
  })
  urlInp.addEventListener('change', async () => {
    if (!S.cfg) return
    configEpoch++
    S.cfg.share_url = urlInp.value.trim()
    await commitConfigNow()
    renderConfig()
  })

  // The upload key is write-only: send a replacement (or an explicit clear), never read it.
  const commitShareKey = async (value: string) => {
    const key = String(value || '').trim()
    try {
      S.cfg = await invoke<ClipConfig>('set_share_key', { shareKey: key })
      const el = document.getElementById('inp-share-key-input') as HTMLInputElement
      if (el) el.value = ''
      renderConfig()
      if (key && isShareConfigured()) {
        resetR2Stats()
        refreshR2Stats({ silent: true })
      }
      showToast('info', key ? 'Upload key saved' : 'Upload key cleared')
    } catch (e) {
      showToast('error', "Couldn't save upload key", String(e))
    }
  }

  const shareKeyInp = document.getElementById('inp-share-key-input') as HTMLInputElement
  // Committing an empty field must never wipe a configured key: only the Clear button does.
  shareKeyInp.addEventListener('change', () => {
    const key = shareKeyInp.value.trim()
    if (key) void commitShareKey(key)
  })
  shareKeyInp.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault()
      const key = shareKeyInp.value.trim()
      if (key) void commitShareKey(key)
    }
  })
  $('btn-clear-share-key').addEventListener('action', () => {
    if (!S.cfg || !S.cfg.has_share_key) return
    void commitShareKey('')
  })
}

export function renderConfig() {
  if (!S.cfg) return

  renderHotkey()

  const slider = (id: string, v: number) => {
    ;($(id) as unknown as { value: number }).value = v
  }
  slider('slider-seconds', S.cfg.seconds)
  slider('slider-bitrate', S.cfg.bitrate_mbps)

  const seg = (id: string, v: string) => {
    ;($(id) as unknown as { value: string }).value = v
  }
  seg('seg-fps', String(S.cfg.fps))
  seg('seg-res', String(Number(S.cfg.max_height || 0)))
  seg('seg-codec', S.cfg.codec || 'h264')
  seg('seg-capture', S.cfg.capture_mode || 'games')

  const outDir = S.cfg.output_dir || ''
  const pathEl = $('txt-output-dir')
  pathEl.textContent = outDir
  pathEl.title = outDir

  const sw = (id: string, v: boolean) => {
    ;($(id) as unknown as { checked: boolean }).checked = v
  }
  const setSlider = (id: string, val: number, enabled: boolean) => {
    const sl = $(id) as unknown as { value: number; disabled: boolean }
    sl.disabled = false
    sl.value = val
    sl.disabled = !enabled
  }

  sw('chk-game-audio', Boolean(S.cfg.game_audio))
  setSlider('slider-game-vol', S.cfg.game_volume, Boolean(S.cfg.game_audio))
  sw('chk-desktop-audio', Boolean(S.cfg.desktop_audio))
  setSlider('slider-desktop-vol', S.cfg.desktop_volume, Boolean(S.cfg.desktop_audio))
  sw('chk-mic-audio', Boolean(S.cfg.mic_audio))
  setSlider('slider-mic-vol', S.cfg.mic_volume, Boolean(S.cfg.mic_audio))

  $('row-mic-device').classList.toggle('is-hidden', !S.cfg.mic_audio)
  if (S.micsLoaded) renderMicList()

  const soundOn = Boolean(S.cfg.sound_on_save)
  const soundVol = Number(S.cfg.sound_volume ?? 100)
  sw('chk-sound-on-save', soundOn)
  setSlider('slider-sound-vol', soundVol, soundOn)

  // Clip sharing
  const urlInp = document.getElementById('inp-share-url') as HTMLInputElement
  if (urlInp && document.activeElement !== urlInp) urlInp.value = S.cfg.share_url || ''
  // The upload key never comes back from the backend: only its presence is known.
  const keyInp = document.getElementById('inp-share-key-input') as HTMLInputElement
  if (keyInp) {
    if (document.activeElement !== keyInp) keyInp.value = ''
    keyInp.placeholder = S.cfg.has_share_key
      ? 'Configured (enter a new key to replace)'
      : 'Secret upload key'
  }
  ;(($('btn-clear-share-key') as unknown as HTMLButtonElement).disabled = !S.cfg.has_share_key)

  // Turning R2 on or off changes what every card button does; changing the share URL invalidates
  // the uploads recorded for it, so the gallery is re-listed.
  const shareKey = shareConfigKey()
  const { renderedShareConfig } = S
  if (renderedShareConfig !== null && renderedShareConfig !== shareKey) {
    refreshAllCardShareUI()
    if (S.clipsLoadedOnce) {
      if (S.activeTab === 'clips') {
        void refreshClips({ silent: true })
      } else {
        S.clipsLoadedOnce = false
      }
    }
  }
  S.renderedShareConfig = shareKey

  const shareReady = isShareConfigured()
  if (!shareReady) resetR2Local()
  if (S.activeTab === 'cloudflare') {
    if (shareReady && S.renderedStatsKey !== shareKey) refreshR2Stats({ silent: true })
    S.renderedStatsKey = shareReady ? shareKey : null
    renderR2()
  }

  renderEstimatedSize()

  window.dispatchEvent(new CustomEvent('ui:sync-height', { detail: S.activeTab !== 'cloudflare' }))
}

function resetR2Local() {
  S.r2Stats = null
  S.r2StatsError = null
  S.renderedStatsKey = null
}

export function resetR2Stats() {
  resetR2Local()
}
