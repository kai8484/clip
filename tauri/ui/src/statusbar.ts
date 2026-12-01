import { invoke } from './tauri'
import { $, S, isOwnRender } from './state'
import { renderHotkey } from './settings'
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

  dot.classList.remove('is-muted', 'is-error')
  txt.classList.remove('is-muted')
  const errorTitle = st.error || ''
  txt.title = errorTitle
  dot.title = errorTitle

  if (!st.running) {
    dot.classList.add('is-muted')
    txt.classList.add('is-muted')
    txt.textContent = 'Recorder closed'
    toggleWrap.classList.add('is-hidden')
    startBtn.classList.remove('is-hidden')
  } else if (st.error) {
    dot.classList.add('is-error')
    txt.textContent = 'Error'
    toggleWrap.classList.remove('is-hidden')
    statusSwitch.checked = Boolean(st.enabled)
    startBtn.classList.add('is-hidden')
  } else if (st.idle_waiting) {
    txt.textContent = 'Waiting for game'
    toggleWrap.classList.remove('is-hidden')
    statusSwitch.checked = true
    startBtn.classList.add('is-hidden')
  } else if (st.enabled) {
    txt.textContent = 'Recording'
    toggleWrap.classList.remove('is-hidden')
    statusSwitch.checked = true
    startBtn.classList.add('is-hidden')
  } else {
    dot.classList.add('is-muted')
    txt.classList.add('is-muted')
    txt.textContent = 'Paused'
    toggleWrap.classList.remove('is-hidden')
    statusSwitch.checked = false
    startBtn.classList.add('is-hidden')
  }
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
      console.error(err)
    } finally {
      togglingPause = false
    }
    renderState()
  })
  $('btn-start-recorder').addEventListener('action', async () => {
    try {
      S.recState = await invoke<RecorderState>('start_recorder')
    } catch (err) {
      console.error(err)
    }
    renderState()
  })
}
