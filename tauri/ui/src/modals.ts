import { invoke } from './tauri'
import { $, S } from './state'
import { fmtBytes, fmtCount } from './format'
import { showToast } from './toasts'
import { askConfirm } from './confirm'
import {
  dropPreviewForPath,
  refreshClips,
  renderClipsGallery,
  rekeyPreviewCache,
} from './clips'
import { commitConfigNow } from './settings'
import type { Clip, DeleteResult } from './types'

let renameTargetClip: Clip | null = null

export function wireRenameDialog() {
  const dialog = $('modal-rename')

  $('btn-rename-save').addEventListener('action', (event) => {
    const detail = (event as CustomEvent<{ waitUntil: (p: Promise<unknown>) => void }>).detail
    detail.waitUntil(submitRename())
  })

  document.getElementById('inp-rename-clip')?.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault()
      ;($('btn-rename-save').querySelector('button') as HTMLButtonElement).click()
    }
  })
  void dialog
}

export function openRenameModal(clip: Clip) {
  renameTargetClip = clip
  $('rename-clip-subtitle').textContent = clip.file_name
  const input = document.getElementById('inp-rename-clip') as HTMLInputElement
  input.value = clip.stem || ''
  $('rename-clip-ext').textContent = clip.ext ? `.${clip.ext}` : ''
  const err = $('rename-clip-error')
  err.textContent = ''
  err.classList.add('is-hidden')
  const dialog = $('modal-rename') as unknown as { open: boolean }
  dialog.open = true
  requestAnimationFrame(() => {
    input.focus()
    input.select()
  })
}

function closeRenameModal() {
  renameTargetClip = null
  ;($('modal-rename') as unknown as { open: boolean }).open = false
}

async function submitRename(): Promise<void> {
  if (!renameTargetClip) return
  const oldClip = renameTargetClip
  const input = document.getElementById('inp-rename-clip') as HTMLInputElement
  const newName = input.value
  const err = $('rename-clip-error')
  err.classList.add('is-hidden')
  try {
    const updated = await invoke<Clip>('rename_clip', { path: oldClip.path, newName })
    rekeyPreviewCache(oldClip.path, updated)
    const listed = S.clips.find((c) => c.path === oldClip.path)
    if (listed) Object.assign(listed, updated)
    if (S.selectedClipPaths.has(oldClip.path)) {
      S.selectedClipPaths.delete(oldClip.path)
      S.selectedClipPaths.add(updated.path)
    }
    closeRenameModal()
    await refreshClips({ silent: true })
    renderClipsGallery()
  } catch (e) {
    err.textContent = String(e)
    err.classList.remove('is-hidden')
  }
}

export function openDeleteModal(paths: string[]) {
  if (!paths || paths.length === 0) return
  const n = paths.length
  const targets = S.clips.filter((c) => paths.includes(c.path))
  const totalBytes = targets.reduce((sum, c) => sum + (c.size_bytes || 0), 0)

  askConfirm({
    title: n === 1 ? 'Delete this clip?' : `Delete ${fmtCount(n)} clips?`,
    subtitle:
      n === 1 && targets[0]
        ? `${targets[0].display_name} · ${fmtBytes(targets[0].size_bytes)}`
        : `${fmtCount(n)} clips · ${fmtBytes(totalBytes)} total`,
    body: [
      n === 1
        ? 'It goes to the Windows Recycle Bin. If you change your mind, you can restore it from there.'
        : 'They go to the Windows Recycle Bin. If you change your mind, you can restore them from there.',
    ],
    confirmLabel: 'Delete',
    agentConfirm: `Deletes ${n === 1 ? '1 clip' : `${fmtCount(n)} clips`} to the Windows Recycle Bin`,
    run: async () => {
      const res = await invoke<DeleteResult>('delete_clips', { paths })
      const deletedSet = new Set(res.deleted || [])
      deletedSet.forEach((p) => {
        S.selectedClipPaths.delete(p)
        dropPreviewForPath(p)
      })
      if (S.selectedClipPaths.size === 0) {
        S.selectMode = false
        S.selectionAnchorIdx = null
      }
      await refreshClips({ silent: true })
      if (res.failed && res.failed.length > 0) {
        const first = res.failed[0]
        showToast('error', `Couldn't delete ${res.failed.length} clip(s)`, `${first.name}: ${first.error}`)
      } else if (deletedSet.size > 0) {
        showToast(
          'info',
          deletedSet.size === 1
            ? 'Clip moved to Recycle Bin'
            : `${fmtCount(deletedSet.size)} clips moved to Recycle Bin`,
        )
      }
    },
  })
}

export function openQuitConfirm(): Promise<boolean> {
  return askConfirm({
    title: 'Quit clip?',
    subtitle: 'Recording stops and everything closes.',
    body: [
      "Recording stops and this window closes. Anything you haven't saved as a clip yet is lost.",
      "If you only want to close the window, use the X: clip keeps recording in the background.",
    ],
    confirmLabel: 'Exit',
    agentConfirm: 'Quits clip and stops recording',
    run: async () => {
      await commitConfigNow()
      await invoke('quit_app')
    },
  })
}
