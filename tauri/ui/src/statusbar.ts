import { invoke } from './tauri'
import { $, S, isOwnRender } from './state'
import { fmtCount, fmtSecs } from './format'
import { renderHotkey } from './settings'
import { showToast } from './toasts'
import type { RecorderState } from './types'

export function renderState() {
  const st = S.recState
  if (!st || !$('status-dot')) return

  renderHotkey()

  ;(($('chk-autostart') as unknown as { checked: boolean }).checked = Boolean(st.autostart))
  const dot = $('status-dot')
  const txt = $('status-text')
  const toggleWrap = $('status-toggle-wrap')
  const statusSwitch = $('chk-status-enabled') as unknown as { checked: boolean }
  const startBtn = $('btn-start-recorder')
  const hint = $('status-hotkey-hint')

  dot.classList.remove('is-muted', 'is-error')
  txt.classList.remove('is-muted')

  if (!st.running) {
    dot.classList.add('is-muted')
    txt.classList.add('is-muted')
    txt.textContent = 'Recorder closed'
    toggleWrap.classList.add('is-hidden')
    startBtn.classList.remove('is-hidden')
    hint.textContent = ''
  } else if (st.error) {
    dot.classList.add('is-error')
    txt.textContent = 'Error'
    toggleWrap.classList.remove('is-hidden')
    statusSwitch.checked = Boolean(st.enabled)
    startBtn.classList.add('is-hidden')
    hint.textContent = `· ${st.error}`
  } else if (st.idle_waiting) {
    txt.textContent = 'Waiting for game'
    toggleWrap.classList.remove('is-hidden')
    statusSwitch.checked = true
    startBtn.classList.add('is-hidden')
    hint.textContent = `· 0% GPU idle · ${st.hotkey_label} saves ${fmtSecs(st.seconds)}`
  } else if (st.enabled) {
    txt.textContent = 'Recording'
    toggleWrap.classList.remove('is-hidden')
    statusSwitch.checked = true
    startBtn.classList.add('is-hidden')
    hint.textContent = `· ${st.hotkey_label} saves the last ${fmtSecs(st.seconds)}`
  } else {
    dot.classList.add('is-muted')
    txt.classList.add('is-muted')
    txt.textContent = 'Paused'
    toggleWrap.classList.remove('is-hidden')
    statusSwitch.checked = false
    startBtn.classList.add('is-hidden')
    hint.textContent = ''
  }

  const clips = st.clips_count || 0
  const clipLabel = `${fmtCount(clips)} ${clips === 1 ? 'clip' : 'clips'}`
  $('status-meta').textContent = st.running ? `~${st.ram_mb} MB RAM · ${clipLabel}` : clipLabel
}

let togglingPause = false

export function wireStatusbar() {
  $('chk-status-enabled').addEventListener('checkedchange', async (e) => {
    const detail = (e as CustomEvent<{ value: boolean; reason?: string; source?: string }>).detail
    if (isOwnRender(detail)) return
    if (togglingPause) return
    if (S.recState && Boolean(S.recState.enabled) === Boolean(detail.value)) return
    togglingPause = true
    try {
      S.recState = await invoke<RecorderState>('pause_resume')
      if (S.cfg && S.recState) {
        (S.cfg as unknown as { enabled?: boolean }).enabled = S.recState.enabled
      }
    } catch (err) {
      showToastError(err)
    } finally {
      togglingPause = false
    }
    renderState()
  })
  $('btn-start-recorder').addEventListener('action', async () => {
    try {
      S.recState = await invoke<RecorderState>('start_recorder')
    } catch (err) {
      showToastError(err)
    }
    renderState()
  })
}

function showToastError(err: unknown) {
  showToast('error', 'Recorder error', String(err))
}
