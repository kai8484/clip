import { invoke } from './tauri'
import { $, S } from './state'
import type { Mic } from './types'

// Device enumeration is a WASAPI probe: only run it once the mic picker is actually needed.
export async function loadMics() {
  try {
    S.mics = (await invoke<Mic[]>('list_mics')) || []
    S.micsLoaded = true
  } catch {
    S.micsLoaded = false
  }
}

export async function ensureMicsLoaded() {
  if (S.micsLoaded) return
  await loadMics()
  renderMicList()
}

type MicSelect = HTMLElement & { items?: unknown; value?: string }

export function renderMicList() {
  if (!S.cfg) return
  const sel = $('sel-mic-device') as MicSelect
  if (!sel) return

  const items: { value: string; label: string }[] = [{ value: '', label: 'Windows default' }]
  let found = S.cfg.mic_device === ''
  for (const m of S.mics) {
    items.push({ value: m.id, label: m.name })
    if (m.id === S.cfg.mic_device) found = true
  }
  if (!found && S.cfg.mic_device) {
    items.push({ value: S.cfg.mic_device, label: 'Microphone disconnected' })
  }
  sel.items = items
  sel.value = S.cfg.mic_device || ''
}
