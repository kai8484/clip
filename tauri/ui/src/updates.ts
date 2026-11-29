import { invoke } from './tauri'
import { $, S } from './state'
import { showToast } from './toasts'
import type { UpdateStatus } from './types'

export function updatePhase(): UpdateStatus['phase'] {
  return (S.updateStatus && S.updateStatus.phase) || 'idle'
}

export function installWizardOpen(): boolean {
  const dialog = $('modal-install') as unknown as { open?: boolean }
  return Boolean(dialog?.open)
}

// Setup must stay untouched: no update chrome while the install wizard owns the window.
export function updatesSuppressed(): boolean {
  return installWizardOpen() || Boolean(S.setupState && S.setupState.needs_setup)
}

function updateStatusText(): string {
  const s: Partial<UpdateStatus> = S.updateStatus ?? {}
  switch (s.phase) {
    case 'checking':
      return 'Checking…'
    case 'up_to_date':
      return 'Up to date'
    case 'available':
      return s.latest_version ? `v${s.latest_version} available` : 'Update available'
    case 'downloading':
      return 'Downloading…'
    case 'ready':
      return 'Restarting…'
    case 'error':
      return s.error || "Couldn't check for updates"
    default:
      return 'Not checked yet'
  }
}

export function renderUpdateUI() {
  const versionEl = $('txt-update-version')
  const statusEl = $('txt-update-status')
  const btn = $('btn-check-updates')
  const pill = $('btn-titlebar-update')
  if (!versionEl || !statusEl || !btn || !pill) return

  const s: Partial<UpdateStatus> = S.updateStatus ?? {}
  const phase = updatePhase()
  const working = phase === 'checking' || phase === 'downloading' || phase === 'ready'
  const canApply = phase === 'available'

  versionEl.textContent = `v${s.current_version || ''}`
  statusEl.textContent = updateStatusText()
  statusEl.classList.toggle('is-error', phase === 'error')
  statusEl.title = statusEl.textContent

  const btnLabel =
    canApply
      ? 'Update available'
      : phase === 'checking'
        ? 'Checking…'
        : phase === 'downloading'
          ? 'Downloading…'
          : phase === 'ready'
            ? 'Restarting…'
            : 'Check for updates'
  btn.querySelector('button')!.textContent = btnLabel
  btn.classList.toggle('btn-primary', canApply)
  btn.classList.toggle('btn-secondary', !canApply)
  ;((btn as unknown as { disabled: boolean }).disabled = working || S.updateBusy || updatesSuppressed())

  const showPill = !updatesSuppressed() && (canApply || phase === 'downloading' || phase === 'ready')
  pill.classList.toggle('is-hidden', !showPill)
  ;((pill as unknown as { disabled: boolean }).disabled = !canApply)
  pill.querySelector('button')!.textContent =
    phase === 'downloading' ? 'Downloading…' : phase === 'ready' ? 'Restarting…' : 'Update available'
}

export async function startUpdateDownload() {
  if (S.updateBusy || updatePhase() !== 'available') return
  S.updateBusy = true
  S.updateStatus = { ...(S.updateStatus || {}), phase: 'downloading', error: null }
  renderUpdateUI()
  try {
    S.updateStatus = await invoke<UpdateStatus>('apply_update')
    renderUpdateUI()
  } catch (e) {
    S.updateBusy = false
    S.updateStatus = { ...(S.updateStatus || {}), phase: 'error', error: String(e) }
    renderUpdateUI()
    showToast('error', "Couldn't install the update", String(e))
  }
}

export async function checkForUpdatesNow() {
  if (S.updateBusy) return
  const phase = updatePhase()
  if (phase === 'available') {
    await startUpdateDownload()
    return
  }
  if (phase === 'checking' || phase === 'downloading' || phase === 'ready') return
  S.updateBusy = true
  S.updateStatus = { ...(S.updateStatus || {}), phase: 'checking', error: null }
  renderUpdateUI()
  try {
    S.updateStatus = await invoke<UpdateStatus>('check_for_updates')
  } catch (e) {
    S.updateStatus = { ...(S.updateStatus || {}), phase: 'error', error: String(e) }
  } finally {
    S.updateBusy = false
    renderUpdateUI()
  }
}

export function wireUpdates() {
  $('btn-titlebar-update').addEventListener('action', startUpdateDownload)
  $('btn-check-updates').addEventListener('action', checkForUpdatesNow)
}
