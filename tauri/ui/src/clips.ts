import { invoke } from './tauri'
import { $, S } from './state'
import { fmtBytes, fmtCount, fmtDurationMs, fmtShortDate } from './format'
import { openDeleteModal, openRenameModal } from './modals'
import type { Clip, ClipPreview, ShareResult } from './types'

const PREVIEW_CACHE_LIMIT = 200
const COPIED_FEEDBACK_MS = 1800

export const SHARE_ICONS: Record<string, string> = {
  share: `<svg viewBox="0 0 12 12" fill="none" aria-hidden="true"><path d="M7.5 2.5H9.5V4.5M9.5 2.5L5.5 6.5M5 3.5H2.5C1.95 3.5 1.5 3.95 1.5 4.5V9.5C1.5 10.05 1.95 10.5 2.5 10.5H7.5C8.05 10.5 8.5 10.05 8.5 9.5V7" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /></svg>`,
  link: `<svg viewBox="0 0 12 12" fill="none" aria-hidden="true"><path d="M4.9 7.1a1.8 1.8 0 0 0 2.6 0l1.5-1.5a1.8 1.8 0 0 0-2.6-2.6l-.8.8" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /><path d="M7.1 4.9a1.8 1.8 0 0 0-2.6 0L3 6.4A1.8 1.8 0 0 0 5.6 9l.8-.8" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /></svg>`,
  file: `<svg viewBox="0 0 12 12" fill="none" aria-hidden="true"><path d="M4.5 4.5H10.5V10.5H4.5V4.5Z" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round" /><path d="M7.5 4.5V1.5H1.5V7.5H4.5" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round" /></svg>`,
  check: `<svg viewBox="0 0 12 12" fill="none" aria-hidden="true"><path d="M2.5 6.2L4.9 8.6L9.5 3.4" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" /></svg>`,
}

interface CardRefs {
  thumbWrap: HTMLElement
  placeholder: HTMLElement
  duration: HTMLElement
  title: HTMLElement
  meta: HTMLElement
  share: HTMLElement
  shareLabel: HTMLElement
  shareIcon: HTMLElement
  menu: Element
}

let clipPreviewCache = new Map<string, ClipPreview>()
const queuedPreviewKeys = new Set<string>()
let previewQueue: { clip: Clip; key: string }[] = []
let activePreviewWorkers = 0
let thumbObserver: IntersectionObserver | null = null
const cardRefs = new WeakMap<HTMLElement, CardRefs>()
const copiedTimers = new Map<string, ReturnType<typeof setTimeout>>()

export function clipCacheKey(c: Clip): string {
  return `${c.path}|${c.size_bytes}|${c.modified_ms}`
}

export function getCachedPreview(c: Clip): ClipPreview | undefined {
  const key = clipCacheKey(c)
  const hit = clipPreviewCache.get(key)
  if (!hit) return undefined
  clipPreviewCache.delete(key)
  clipPreviewCache.set(key, hit)
  return hit
}

export function prunePreviewCache() {
  while (clipPreviewCache.size > PREVIEW_CACHE_LIMIT) {
    const oldest = clipPreviewCache.keys().next()
    if (oldest.done) break
    clipPreviewCache.delete(oldest.value)
  }
}

export function dropPreviewForPath(path: string) {
  const prefix = `${path}|`
  for (const key of Array.from(clipPreviewCache.keys())) {
    if (key.startsWith(prefix)) clipPreviewCache.delete(key)
  }
}

function cachePreview(key: string, preview: ClipPreview) {
  clipPreviewCache.set(key, preview)
  prunePreviewCache()
}

export function rekeyPreviewCache(oldPath: string, updated: Clip) {
  const key = Array.from(clipPreviewCache.keys()).find((k) => k.startsWith(`${oldPath}|`))
  const cached = key ? clipPreviewCache.get(key) : undefined
  dropPreviewForPath(oldPath)
  if (cached) cachePreview(clipCacheKey(updated), cached)
}

function clipMetaText(c: Clip): string {
  const cached = getCachedPreview(c)
  let h = cached?.height ?? c.height
  if (h === 1088) h = 1080
  const parts = [fmtBytes(c.size_bytes)]
  if (h) parts.push(`${h}p`)
  const d = fmtShortDate(c.modified_ms)
  if (d) parts.push(d)
  return parts.join(' · ')
}

export function currentClipForCard(wrapper: HTMLElement): Clip | null {
  const idx = Number(wrapper.dataset.index)
  return S.clips[idx] || null
}

export function isShareConfigured(): boolean {
  return Boolean(S.cfg && S.cfg.share_url?.trim() && S.cfg.has_share_key)
}

export function shareConfigKey(): string {
  return `${(S.cfg?.share_url || '').trim()}|${S.cfg?.has_share_key ? '1' : '0'}`
}

function isClipUploading(clip: Clip): boolean {
  return S.sharingPaths.has(clip?.path) || Boolean(clip?.uploading)
}

interface ShareSpec {
  label: string
  title: string
  aria: string
  icon: string | null
  busy: boolean
  copied?: boolean
}

function shareButtonSpec(clip: Clip | null): ShareSpec {
  if (clip && isClipUploading(clip)) {
    return { label: 'Uploading…', title: 'Uploading…', aria: 'Uploading…', icon: null, busy: true }
  }
  if (!isShareConfigured()) {
    return { label: 'Copy file', title: 'Copy file to clipboard', aria: 'Copy file to clipboard', icon: SHARE_ICONS.file, busy: false }
  }
  if (clip?.uploaded_url && copiedTimers.has(clip.path)) {
    return { label: 'Link copied', title: 'Link copied to clipboard', aria: 'Link copied to clipboard', icon: SHARE_ICONS.check, busy: false, copied: true }
  }
  if (clip?.uploaded_url) {
    return { label: 'Copy link', title: 'Copy link to clipboard', aria: 'Copy link to clipboard', icon: SHARE_ICONS.link, busy: false }
  }
  return { label: 'Share link', title: 'Share & copy link', aria: 'Share and copy link', icon: SHARE_ICONS.share, busy: false }
}

function applyShareButtonUI(refs: CardRefs | undefined, clip: Clip | null) {
  if (!refs) return
  const spec = shareButtonSpec(clip)
  const btn = refs.share as HTMLElement & { disabled: boolean }
  btn.disabled = spec.busy
  btn.classList.toggle('is-busy', spec.busy)
  btn.classList.toggle('is-copied', Boolean(spec.copied))
  const inner = btn.querySelector('button')
  if (inner) {
    inner.title = spec.title
    inner.setAttribute('aria-label', spec.aria)
  }
  if (refs.shareLabel.textContent !== spec.label) refs.shareLabel.textContent = spec.label
  if (spec.icon) refs.shareIcon.innerHTML = spec.icon
  refs.shareIcon.style.display = spec.icon ? '' : 'none'
}

function applyPreviewToCard(wrapper: HTMLElement, clip: Clip, preview: ClipPreview) {
  const refs = cardRefs.get(wrapper)
  if (!refs || !preview) return
  if (preview.thumb_url) {
    let img = refs.thumbWrap.querySelector<HTMLImageElement>('img.clip-thumb')
    if (!img) {
      img = document.createElement('img')
      img.className = 'clip-thumb'
      img.decoding = 'async'
      img.loading = 'lazy'
      img.draggable = false
      img.addEventListener('error', () => {
        img?.remove()
        refs.placeholder.textContent = 'No preview'
        refs.placeholder.classList.remove('is-hidden')
      })
      refs.thumbWrap.insertBefore(img, refs.placeholder)
    }
    img.alt = clip.display_name
    if (img.src !== preview.thumb_url) img.src = preview.thumb_url
    refs.placeholder.classList.add('is-hidden')
  } else {
    refs.placeholder.textContent = 'No preview'
    refs.placeholder.classList.remove('is-hidden')
  }
  const durStr = fmtDurationMs(preview.duration_ms ?? clip.duration_ms)
  if (durStr) {
    refs.duration.textContent = durStr
    refs.duration.classList.remove('is-hidden')
  } else {
    refs.duration.classList.add('is-hidden')
  }
  refs.meta.textContent = clipMetaText(clip)
}

function pumpPreviewQueue() {
  while (activePreviewWorkers < 4 && previewQueue.length > 0) {
    const item = previewQueue.shift()
    if (!item) break
    const { clip, key } = item
    if (clipPreviewCache.has(key)) {
      queuedPreviewKeys.delete(key)
      continue
    }
    activePreviewWorkers++
    invoke<ClipPreview>('get_clip_preview', { path: clip.path })
      .then((res) => {
        cachePreview(key, res)
        const wrapper = S.cardMap.get(clip.path)
        if (wrapper && wrapper.dataset.key === key) applyPreviewToCard(wrapper, clip, res)
      })
      .catch(() => {})
      .finally(() => {
        queuedPreviewKeys.delete(key)
        activePreviewWorkers--
        pumpPreviewQueue()
      })
  }
}

function enqueuePreview(clip: Clip, urgent = false) {
  const key = clipCacheKey(clip)
  if (clipPreviewCache.has(key) || queuedPreviewKeys.has(key)) return
  queuedPreviewKeys.add(key)
  const job = { clip, key }
  if (urgent) previewQueue.unshift(job)
  else previewQueue.push(job)
  pumpPreviewQueue()
}

function ensureThumbObserver() {
  if (thumbObserver) thumbObserver.disconnect()
  const root = document.querySelector('.content-scroll')
  thumbObserver = new IntersectionObserver(
    (entries) => {
      for (const entry of entries) {
        if (!entry.isIntersecting) continue
        const target = entry.target as HTMLElement
        const wrapper = target.closest<HTMLElement>('.clip-menu') ?? target
        const clip = currentClipForCard(wrapper)
        if (clip) enqueuePreview(clip, true)
        thumbObserver?.unobserve(target)
      }
    },
    { root, rootMargin: '180px 0px' },
  )
}

function observeCardPreview(wrapper: HTMLElement) {
  if (!thumbObserver) return
  const target = cardRefs.get(wrapper)?.thumbWrap ?? wrapper.querySelector<HTMLElement>('.clip-card') ?? wrapper
  thumbObserver.observe(target)
}

function buildClipCard(clip: Clip): HTMLElement {
  const menu = document.createElement('ui-menu') as HTMLElement & { items?: unknown }
  menu.className = 'clip-menu'
  menu.dataset.path = clip.path
  menu.setAttribute('aria-label', `Actions for ${clip.display_name}`)

  const trigger = document.createElement('ui-menu-context-trigger') as HTMLElement & {
    payload?: unknown
  }
  trigger.setAttribute('tabindex', '0')
  trigger.setAttribute('aria-label', `Actions for ${clip.display_name}`)
  trigger.className = 'clip-context-area'

  const card = document.createElement('article')
  card.className = 'glass-card clip-card'

  const thumbWrap = document.createElement('div')
  thumbWrap.className = 'clip-thumb-wrap'
  thumbWrap.title = clip.file_name

  const placeholder = document.createElement('div')
  placeholder.className = 'clip-thumb-placeholder'
  placeholder.textContent = 'Loading…'
  thumbWrap.appendChild(placeholder)

  const durBadge = document.createElement('span')
  durBadge.className = 'clip-duration is-hidden'
  thumbWrap.appendChild(durBadge)

  thumbWrap.addEventListener('click', (e) => {
    const target = e.target as Element
    if (target.closest('[data-slot="menu-content"]')) return
    toggleClipSelection(Number(menu.dataset.index), {
      range: e.shiftKey,
      additive: e.ctrlKey || e.metaKey,
    })
  })

  card.addEventListener('contextmenu', (e) => {
    e.preventDefault()
    const target = currentClipForCard(menu)
    if (!target) return
    if (!S.selectedClipPaths.has(target.path)) {
      S.selectedClipPaths.clear()
      S.selectedClipPaths.add(target.path)
      S.selectionAnchorIdx = Number(menu.dataset.index)
      updateCardSelectionUI()
    }
  })

  const body = document.createElement('div')
  body.className = 'clip-body'

  const title = document.createElement('div')
  title.className = 'clip-title'
  title.textContent = clip.display_name
  title.title = clip.file_name

  const meta = document.createElement('div')
  meta.className = 'clip-meta'
  meta.textContent = clipMetaText(clip)

  const actions = document.createElement('div')
  actions.className = 'clip-actions'

  const shareBtn = document.createElement('ui-button') as unknown as HTMLButtonElement & { disabled: boolean }
  shareBtn.className = 'clip-share-btn'
  shareBtn.innerHTML = `<button type="button" class="btn-xs"><span class="share-icon">${SHARE_ICONS.share}</span><span class="share-label">Share link</span></button>`

  const iconActions = document.createElement('div')
  iconActions.className = 'clip-icon-actions'
  const iconBtn = (cls: string, label: string, icon: string) => {
    const b = document.createElement('ui-button') as unknown as HTMLButtonElement & { disabled: boolean }
    b.className = cls
    b.innerHTML = `<button type="button" aria-label="${label}" title="${label}">${icon}</button>`
    return b
  }
  const labelWith = (label: string) => `${label} ${clip.display_name}`
  const revealBtn = iconBtn('clip-icon-btn', labelWith('View in File Explorer'), `<svg viewBox="0 0 14 14" fill="none" aria-hidden="true"><path d="M1.5 2.5H5.5L7 4.5H12.5V11.5H1.5V2.5Z" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round" /></svg>`)
  const renameBtn = iconBtn('clip-icon-btn', labelWith('Rename clip'), `<svg viewBox="0 0 14 14" fill="none" aria-hidden="true"><path d="M10 2L12 4L4.5 11.5H2.5V9.5L10 2Z" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round" /></svg>`)
  const deleteBtn = iconBtn('clip-icon-btn is-danger', labelWith('Delete clip'), `<svg viewBox="0 0 14 14" fill="none" aria-hidden="true"><path d="M2.5 3.5H11.5M5.5 3.5V1.5H8.5V3.5M4.5 3.5V11.5H9.5V3.5" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /></svg>`)

  actions.append(shareBtn, iconActions)
  body.append(title, meta, actions)
  iconActions.append(revealBtn, renameBtn, deleteBtn)

  card.append(thumbWrap, body)
  trigger.appendChild(card)
  menu.appendChild(trigger)

  const menuContent = document.createElement('ui-menu-content')
  menuContent.className = 'context-menu'
  menuContent.setAttribute('hidden', '')
  menu.appendChild(menuContent)

  trigger.payload = clip

  menu.addEventListener('payloadchange', (event) => {
    const payloadClip = (event as CustomEvent).detail.value as Clip | undefined
    if (!payloadClip) return
    renderClipMenuItems(menuContent, payloadClip)
  })
  menu.addEventListener('action', (event) => {
    const value = (event as CustomEvent<{ value: string }>).detail.value
    const target = currentClipForCard(menu)
    if (!target) return
    switch (value) {
      case 'copy-file':
        copyClipFile(target)
        break
      case 'share-link':
      case 'copy-link':
        shareClip(target)
        break
      case 'reveal':
        revealClipInExplorer(target.path)
        break
      case 'rename':
        openRenameModal(target)
        break
      case 'delete':
        openDeleteModal([target.path])
        break
      case 'delete-selected':
        openDeleteModal(S.clips.filter((c) => S.selectedClipPaths.has(c.path)).map((c) => c.path))
        break
      case 'clear-selection':
        clearClipSelection()
        break
    }
  })

  const refs: CardRefs = {
    thumbWrap,
    placeholder,
    duration: durBadge,
    title,
    meta,
    share: shareBtn,
    shareLabel: shareBtn.querySelector('.share-label')!,
    shareIcon: shareBtn.querySelector('.share-icon')!,
    menu,
  }
  cardRefs.set(menu, refs)
  applyShareButtonUI(refs, clip)

  revealBtn.addEventListener('action', () => {
    const target = currentClipForCard(menu)
    if (target) revealClipInExplorer(target.path)
  })
  renameBtn.addEventListener('action', () => {
    const target = currentClipForCard(menu)
    if (target) openRenameModal(target)
  })
  deleteBtn.addEventListener('action', () => {
    const target = currentClipForCard(menu)
    if (target) openDeleteModal([target.path])
  })
  shareBtn.addEventListener('action', () => {
    const target = currentClipForCard(menu)
    if (!target) return
    if (!isShareConfigured()) copyClipFile(target)
    else shareClip(target)
  })

  return menu
}

function renderClipMenuItems(content: Element, clip: Clip) {
  content.replaceChildren()
  const addItem = (value: string, label: string, destructive = false) => {
    const item = document.createElement('ui-menu-item')
    item.className = 'context-item'
    item.setAttribute('value', value)
    if (destructive) item.setAttribute('destructive', '')
    item.textContent = label
    content.appendChild(item)
  }
  const selectedList = S.clips.filter((c) => S.selectedClipPaths.has(c.path))
  if (selectedList.length > 1) {
    addItem('delete-selected', `Delete ${fmtCount(selectedList.length)} selected`, true)
    addItem('clear-selection', 'Clear selection')
    return
  }
  if (!isShareConfigured()) addItem('copy-file', 'Copy file')
  else if (clip.uploaded_url) addItem('copy-link', 'Copy link')
  else addItem('share-link', 'Share & copy link')
  addItem('reveal', 'View in File Explorer')
  addItem('rename', 'Rename')
  content.appendChild(Object.assign(document.createElement('ui-menu-separator'), { className: 'context-sep' }))
  addItem('delete', 'Delete', true)
}

export function updateCardSelectionUI() {
  const page = $('page-clips')
  const isSelecting = S.selectMode || S.selectedClipPaths.size > 0
  page.classList.toggle('is-selecting', isSelecting)
  $('clips-actions-normal').classList.toggle('is-hidden', isSelecting)
  $('clips-actions-select').classList.toggle('is-hidden', !isSelecting)
  const selectBtn = $('btn-clips-select') as unknown as HTMLButtonElement
  selectBtn.disabled = S.clips.length === 0

  if (isSelecting) {
    const selCount = S.selectedClipPaths.size
    const selBytes = S.clips
      .filter((c) => S.selectedClipPaths.has(c.path))
      .reduce((sum, c) => sum + (c.size_bytes || 0), 0)
    $('clips-summary').textContent =
      selCount > 0 ? `${fmtCount(selCount)} selected · ${fmtBytes(selBytes)}` : 'Select clips to delete'

    const allSelected = S.clips.length > 0 && selCount === S.clips.length
    type Btn = HTMLElement & { disabled: boolean }
    const selectAllBtn = $('btn-clips-select-all') as Btn
    selectAllBtn.querySelector('button')!.textContent = allSelected ? 'Deselect all' : 'Select all'
    selectAllBtn.disabled = S.clips.length === 0
    const delBtn = $('btn-clips-delete-bulk')
    ;(delBtn as unknown as HTMLButtonElement).disabled = selCount === 0
    delBtn.querySelector('button')!.textContent =
      selCount > 0 ? `Delete (${fmtCount(selCount)})` : 'Delete'
  } else {
    const totalBytes = S.clips.reduce((sum, c) => sum + (c.size_bytes || 0), 0)
    const countText = `${fmtCount(S.clips.length)} ${S.clips.length === 1 ? 'clip' : 'clips'}`
    $('clips-summary').textContent =
      S.clips.length > 0 ? `${countText} · ${fmtBytes(totalBytes)}` : countText
  }

  for (const wrapper of S.cardMap.values()) {
    const clip = currentClipForCard(wrapper)
    const isSel = clip ? S.selectedClipPaths.has(clip.path) : false
    wrapper.querySelector('.clip-card')?.classList.toggle('is-selected', isSel)
  }
}

export function clearClipSelection() {
  S.selectMode = false
  S.selectedClipPaths.clear()
  S.selectionAnchorIdx = null
  updateCardSelectionUI()
}

export function toggleClipSelection(
  idx: number,
  { range = false, additive = false, forceToggle = false } = {},
) {
  const clip = S.clips[idx]
  if (!clip) return
  if (range && S.selectionAnchorIdx != null && S.selectionAnchorIdx < S.clips.length) {
    const lo = Math.min(S.selectionAnchorIdx, idx)
    const hi = Math.max(S.selectionAnchorIdx, idx)
    if (!additive) S.selectedClipPaths.clear()
    for (let i = lo; i <= hi; i++) S.selectedClipPaths.add(S.clips[i].path)
  } else if (forceToggle || additive || S.selectMode) {
    if (S.selectedClipPaths.has(clip.path)) S.selectedClipPaths.delete(clip.path)
    else S.selectedClipPaths.add(clip.path)
    S.selectionAnchorIdx = idx
  } else {
    if (S.selectedClipPaths.size === 1 && S.selectedClipPaths.has(clip.path)) {
      S.selectedClipPaths.clear()
      S.selectionAnchorIdx = null
    } else {
      S.selectedClipPaths.clear()
      S.selectedClipPaths.add(clip.path)
      S.selectionAnchorIdx = idx
    }
  }
  updateCardSelectionUI()
}

export function updateClipCard(wrapper: HTMLElement, clip: Clip, idx: number) {
  const key = clipCacheKey(clip)
  const keyChanged = wrapper.dataset.key !== key
  wrapper.dataset.path = clip.path
  wrapper.dataset.index = String(idx)

  const refs = cardRefs.get(wrapper)
  const isSelected = S.selectedClipPaths.has(clip.path)
  wrapper.querySelector('.clip-card')?.classList.toggle('is-selected', isSelected)
  if (refs) {
    refs.thumbWrap.title = clip.file_name
    refs.title.textContent = clip.display_name
    refs.title.title = clip.file_name
    wrapper.setAttribute('aria-label', `Actions for ${clip.display_name}`)
    const trigger = wrapper.querySelector('ui-menu-context-trigger') as HTMLElement & {
      payload?: unknown
    }
    if (trigger) {
      trigger.payload = clip
      trigger.setAttribute('aria-label', `Actions for ${clip.display_name}`)
    }
    // The three icon buttons share one class; order is reveal, rename, delete.
    const iconButtons = wrapper.querySelectorAll('.clip-icon-btn button')
    iconButtons[0]?.setAttribute('aria-label', `View in File Explorer ${clip.display_name}`)
    iconButtons[1]?.setAttribute('aria-label', `Rename clip ${clip.display_name}`)
    iconButtons[2]?.setAttribute('aria-label', `Delete clip ${clip.display_name}`)
  }

  if (keyChanged) {
    wrapper.dataset.key = key
    if (refs) {
      refs.thumbWrap.querySelector('img.clip-thumb')?.remove()
      refs.placeholder.textContent = 'Loading…'
      refs.placeholder.classList.remove('is-hidden')
      refs.duration.classList.add('is-hidden')
    }
  }

  const cached = getCachedPreview(clip)
  if (cached) {
    applyPreviewToCard(wrapper, clip, cached)
  } else if (refs) {
    refs.meta.textContent = clipMetaText(clip)
    const dur = fmtDurationMs(clip.duration_ms)
    if (dur) {
      refs.duration.textContent = dur
      refs.duration.classList.remove('is-hidden')
    }
    if (S.activeTab === 'clips') observeCardPreview(wrapper)
  }

  applyShareButtonUI(refs, clip)
}

export function resetClipsView() {
  for (const timer of copiedTimers.values()) clearTimeout(timer)
  copiedTimers.clear()
  clipPreviewCache = new Map()
  previewQueue = []
  queuedPreviewKeys.clear()
  S.cardMap.clear()
  S.clips = []
  S.selectMode = false
  S.selectedClipPaths.clear()
  S.selectionAnchorIdx = null
  S.clipsLoadedOnce = false
  S.clipsLoadedDir = null
  $('clips-grid')?.replaceChildren()
  updateCardSelectionUI()
}

function clipsSignature(list: Clip[]): string {
  return list
    .map(
      (c) =>
        `${c.path}|${c.size_bytes}|${c.modified_ms}|${c.uploaded_url || ''}|${c.uploading ? '1' : '0'}`,
    )
    .join('\n')
}

export function renderClipsGallery() {
  const grid = $('clips-grid')
  const empty = $('clips-empty')
  const scrollEl = document.querySelector('.content-scroll')
  const prevScroll = scrollEl ? scrollEl.scrollTop : 0

  const validPaths = new Set(S.clips.map((c) => c.path))
  for (const p of Array.from(S.selectedClipPaths)) {
    if (!validPaths.has(p)) S.selectedClipPaths.delete(p)
  }
  for (const p of Array.from(S.sharingPaths)) {
    if (!validPaths.has(p)) S.sharingPaths.delete(p)
  }
  for (const p of Array.from(copiedTimers.keys())) {
    if (!validPaths.has(p)) clearCopiedTimer(p)
  }
  if (S.clips.length === 0) {
    S.selectMode = false
    S.selectionAnchorIdx = null
  }

  const hint = $('clips-empty-hint')
  if (hint) {
    const key = S.recState && S.recState.hotkey_label ? S.recState.hotkey_label : 'F9'
    hint.textContent = `Press ${key} while playing to save a clip.`
  }

  empty.classList.toggle('is-hidden', S.clips.length > 0)
  grid.classList.toggle('is-hidden', S.clips.length === 0)

  ensureThumbObserver()

  for (const [path, wrapper] of Array.from(S.cardMap)) {
    if (!validPaths.has(path)) {
      wrapper.remove()
      cardRefs.delete(wrapper)
      S.cardMap.delete(path)
      dropPreviewForPath(path)
    }
  }
  S.clips.forEach((clip, idx) => {
    let wrapper = S.cardMap.get(clip.path)
    if (!wrapper) {
      wrapper = buildClipCard(clip)
      S.cardMap.set(clip.path, wrapper)
    }
    updateClipCard(wrapper, clip, idx)
    if (grid.children[idx] !== wrapper) {
      grid.insertBefore(wrapper, grid.children[idx] || null)
    }
  })

  updateCardSelectionUI()
  if (scrollEl && prevScroll > 0) scrollEl.scrollTop = prevScroll
  if (S.activeTab === 'clips') {
    window.dispatchEvent(new CustomEvent('clipsgallery:rendered'))
  }
}

export function observePendingPreviews() {
  ensureThumbObserver()
  for (const wrapper of S.cardMap.values()) {
    const clip = currentClipForCard(wrapper)
    if (!clip) continue
    const cached = getCachedPreview(clip)
    if (cached) applyPreviewToCard(wrapper, clip, cached)
    else observeCardPreview(wrapper)
  }
}

export async function refreshClips({ silent = false } = {}) {
  try {
    const list = await invoke<Clip[]>('list_clips')
    const next = Array.isArray(list) ? list : []
    const curDir = S.cfg ? S.cfg.output_dir : null
    const unchanged =
      S.clipsLoadedOnce &&
      S.clipsLoadedDir === curDir &&
      clipsSignature(S.clips) === clipsSignature(next)
    S.clipsLoadedOnce = true
    S.clipsLoadedDir = curDir
    if (!unchanged) {
      S.clips = next
      renderClipsGallery()
    }
  } catch (e) {
    if (!silent) console.error(e)
  }
}

export async function revealClipInExplorer(path: string) {
  try {
    await invoke('reveal_clip', { path })
  } catch (e) {
    console.error(e)
  }
}

export function updateCardShareByPath(path: string) {
  const wrapper = S.cardMap.get(path)
  if (!wrapper) return
  const clip = S.clips.find((c) => c.path === path) || null
  applyShareButtonUI(cardRefs.get(wrapper), clip)
}

export function refreshAllCardShareUI() {
  for (const wrapper of S.cardMap.values()) {
    applyShareButtonUI(cardRefs.get(wrapper), currentClipForCard(wrapper))
  }
}

function clearCopiedTimer(path: string) {
  const timer = copiedTimers.get(path)
  if (timer !== undefined) clearTimeout(timer)
  copiedTimers.delete(path)
}

function markClipCopied(path: string) {
  clearCopiedTimer(path)
  copiedTimers.set(
    path,
    setTimeout(() => {
      copiedTimers.delete(path)
      updateCardShareByPath(path)
    }, COPIED_FEEDBACK_MS),
  )
  updateCardShareByPath(path)
}

export function setClipShareState(
  path: string,
  { uploading, uploadedUrl }: { uploading?: boolean; uploadedUrl?: string } = {},
) {
  if (uploading) S.sharingPaths.add(path)
  else if (uploading === false) S.sharingPaths.delete(path)

  const clip = S.clips.find((c) => c.path === path)
  if (clip) {
    if (uploading !== undefined) clip.uploading = Boolean(uploading)
    if (uploadedUrl !== undefined) clip.uploaded_url = uploadedUrl || null
  }
  updateCardShareByPath(path)
}

export async function copyClipFile(clip: Clip) {
  if (!clip) return
  try {
    await invoke('copy_clip_file', { path: clip.path })
  } catch (e) {
    console.error(e)
  }
}

export async function shareClip(clip: Clip) {
  if (!clip) return
  if (!isShareConfigured()) {
    await copyClipFile(clip)
    return
  }
  if (isClipUploading(clip)) return

  const needsUpload = !clip.uploaded_url
  if (needsUpload) setClipShareState(clip.path, { uploading: true })
  try {
    const res = await invoke<ShareResult>('share_clip', { path: clip.path })
    let copied = Boolean(res.copied)
    if (!copied && res.url && navigator.clipboard?.writeText) {
      try {
        await navigator.clipboard.writeText(res.url)
        copied = true
      } catch {}
    }
    if (res.url) setClipShareState(clip.path, { uploadedUrl: res.url })
    if (res.url && copied) markClipCopied(clip.path)
  } catch (e) {
    console.error(e)
  } finally {
    if (needsUpload) setClipShareState(clip.path, { uploading: false })
  }
}

