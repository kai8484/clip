import { invoke } from './tauri'
import { $, S, isOwnRender } from './state'
import {
  fmtBytes,
  fmtCount,
  fmtStorageSize,
  fmtTtl,
  plural,
} from './format'
import { showToast } from './toasts'
import { askConfirm } from './confirm'
import { isShareConfigured, refreshClips } from './clips'
import { renderConfig } from './settings'
import { R2_FREE_TIER_FALLBACK, R2_TTL_CAPTION_FRIEND, R2_TTL_CAPTION_OWNER } from './state'
import type { ClipConfig, Friend, PurgeResult, RevokeResult, R2Stats } from './types'

interface StorageView {
  summary: string
  detail: string
  tone: 'muted' | 'error' | 'live'
  pct: number
}

// Everything the storage card shows, resolved into one place so the states cannot disagree.
function r2StorageView(): StorageView {
  if (!isShareConfigured()) {
    return {
      summary: 'Not connected',
      detail: 'Connect Cloudflare R2 to see storage usage.',
      tone: 'muted',
      pct: 0,
    }
  }
  if (S.r2StatsError) {
    return { summary: S.r2StatsError, detail: '', tone: 'error', pct: 0 }
  }
  if (!S.r2Stats) {
    return { summary: 'Loading…', detail: 'Reading bucket usage…', tone: 'muted', pct: 0 }
  }
  const st = S.r2Stats
  const free = Number(st.free_tier_bytes) > 0 ? Number(st.free_tier_bytes) : R2_FREE_TIER_FALLBACK
  const used = Math.max(0, Number(st.used_bytes || 0))
  const bucketUsed = Math.max(0, Number(st.bucket_used_bytes || 0))

  if (st.role === 'friend') {
    const quota = Math.max(0, Number(st.quota_bytes || 0))
    const detail = `${plural(st.clip_count, 'clip', 'clips')} · ${plural(st.object_count ?? 0, 'object', 'objects')} (yours)`
    if (quota > 0) {
      return {
        summary: `${fmtBytes(used)} of ${fmtStorageSize(quota)} limit used · ${fmtStorageSize(Math.max(0, quota - used))} left`,
        detail,
        tone: 'live',
        pct: Math.min(100, (used / quota) * 100),
      }
    }
    return {
      summary: `${fmtBytes(used)} used by you · ${fmtStorageSize(Math.max(0, free - bucketUsed))} of ${fmtStorageSize(free)} bucket free tier left`,
      detail,
      tone: 'live',
      pct: free > 0 ? Math.min(100, (bucketUsed / free) * 100) : 0,
    }
  }

  const detail = `You: ${plural(st.clip_count, 'clip', 'clips')} (${fmtBytes(used)}) · Bucket total: ${plural(st.bucket_clip_count, 'clip', 'clips')} (${fmtBytes(bucketUsed)})`
  return {
    summary:
      bucketUsed > free
        ? `${fmtBytes(bucketUsed)} used · over ${fmtStorageSize(free)} free tier`
        : `${fmtBytes(bucketUsed)} used · ${fmtStorageSize(Math.max(0, free - bucketUsed))} of ${fmtStorageSize(free)} free tier left`,
    detail,
    tone: 'live',
    pct: free > 0 ? Math.min(100, (bucketUsed / free) * 100) : 0,
  }
}

// Either half of the credentials is enough to have something to disconnect.
function r2ConnectedAny(): boolean {
  return Boolean(S.cfg && (S.cfg.share_url?.trim() || S.cfg.has_share_key))
}

function r2ConnectionLabel(): string {
  if (!isShareConfigured()) {
    return r2ConnectedAny() ? 'Not connected — set both Share URL and Upload key' : 'Not connected'
  }
  if (S.r2Stats?.role === 'friend') return `Connected as Friend (${S.r2Stats.label || 'invite'})`
  if (S.r2Stats?.role === 'owner') return 'Connected as Owner'
  return 'Connected'
}

function friendMeta(friend: Friend): string {
  const quota = Math.max(0, Number(friend.quota_bytes || 0))
  const used =
    quota > 0 ? `${fmtBytes(friend.used_bytes)} of ${fmtStorageSize(quota)}` : `${fmtBytes(friend.used_bytes)}`
  return `${plural(friend.clip_count, 'clip', 'clips')} · ${used} · Auto-delete ${fmtTtl(friend.ttl_seconds)}`
}

function renderFriends() {
  const list = $('r2-friends-list')
  if (!list) return
  list.replaceChildren()
  const friends = S.r2Stats?.role === 'owner' && Array.isArray(S.r2Stats.friends) ? S.r2Stats.friends : []
  if (friends.length === 0) {
    const empty = document.createElement('span')
    empty.className = 'r2-friend-empty'
    empty.textContent = 'No friend invites yet.'
    list.appendChild(empty)
    return
  }
  for (const friend of friends) {
    const row = document.createElement('div')
    row.className = 'r2-friend-row'

    const main = document.createElement('div')
    main.className = 'r2-friend-main'
    const name = document.createElement('span')
    name.className = 'r2-friend-name'
    name.textContent = friend.label || 'Friend'
    name.title = name.textContent
    const meta = document.createElement('span')
    meta.className = 'r2-friend-meta'
    meta.textContent = friendMeta(friend)
    main.append(name, meta)

    const revoke = document.createElement('ui-button') as unknown as HTMLButtonElement & {
      disabled: boolean
    }
    revoke.className = 'btn-secondary'
    revoke.innerHTML = `<button type="button" title="Revoke the invite for ${friend.label || 'this friend'}">Revoke</button>`
    revoke.dataset.revokeId = friend.id
    revoke.disabled = S.r2Revoking
    revoke.addEventListener('action', () => {
      void openR2RevokeModal(friend)
    })

    row.append(main, revoke)
    list.appendChild(row)
  }
}

export function renderR2() {
  const summary = $('r2-storage-summary')
  if (!summary) return
  const configured = isShareConfigured()
  const isOwner = S.r2Stats?.role === 'owner'
  const view = r2StorageView()

  summary.textContent = view.summary
  summary.title = view.summary
  summary.classList.toggle('is-muted', view.tone === 'muted')
  summary.classList.toggle('is-error', view.tone === 'error')
  $('r2-storage-detail').textContent = view.detail

  const meter = $('r2-storage-meter') as unknown as { value: number }
  meter.value = view.pct
  $('r2-storage-meter').classList.toggle('is-high', view.pct >= 90)

  const refreshBtn = $('btn-r2-refresh') as unknown as HTMLButtonElement & { disabled: boolean }
  refreshBtn.disabled = !configured || S.r2StatsLoading
  refreshBtn.querySelector('button')!.textContent = S.r2StatsLoading ? 'Refreshing…' : 'Refresh'

  // A pasted invite is only needed until both halves of a connection are saved.
  $('card-r2-invite-import').classList.toggle('is-hidden', configured)
  $('r2-connection-status').textContent = r2ConnectionLabel()
  ;(($('btn-r2-disconnect') as unknown as HTMLButtonElement).disabled = !r2ConnectedAny())

  // A TTL the Worker returns but no preset covers must not light up a pill.
  const ttl = S.r2Stats ? Number(S.r2Stats.ttl_seconds || 0) : null
  let presetMatched = false
  const seg = $('seg-r2-ttl') as unknown as { value: string | null; disabled: boolean }
  seg.disabled = false
  if (ttl !== null) {
    const known = [86400, 259200, 604800, 1209600, 2592000, 0]
    if (known.includes(ttl)) {
      seg.value = String(ttl)
      presetMatched = true
    } else {
      seg.value = null
    }
  }
  seg.disabled = !configured || S.r2TtlSaving || S.r2StatsLoading
  const ttlCaption = S.r2Stats?.role === 'friend' ? R2_TTL_CAPTION_FRIEND : R2_TTL_CAPTION_OWNER
  $('r2-ttl-hint').textContent =
    ttl !== null && !presetMatched ? `Custom (${fmtTtl(ttl)}) · ${ttlCaption}` : ttlCaption

  // Friends only ever delete their own clips; the bucket-wide wipe is Owner-only.
  const mineBtn = $('btn-r2-delete-mine') as unknown as HTMLButtonElement & { disabled: boolean }
  const allBtn = $('btn-r2-delete-all') as unknown as HTMLButtonElement & { disabled: boolean }
  mineBtn.classList.toggle('is-hidden', !configured)
  mineBtn.classList.toggle('btn-danger', isOwner)
  mineBtn.classList.toggle('btn-danger-solid', !isOwner)
  mineBtn.disabled = !configured || S.r2Purging
  mineBtn.querySelector('button')!.textContent =
    S.r2Purging && S.r2PurgeScope === 'mine'
      ? 'Deleting…'
      : isOwner
        ? 'Delete my clips'
        : 'Delete my clips in R2'

  allBtn.classList.toggle('is-hidden', !(configured && isOwner))
  allBtn.disabled = !configured || S.r2Purging
  allBtn.querySelector('button')!.textContent =
    S.r2Purging && S.r2PurgeScope === 'all' ? 'Deleting…' : "Delete everybody's clips"

  $('card-r2-invites').classList.toggle('is-hidden', !(configured && isOwner))
  const createBtn = $('btn-r2-create-invite') as unknown as HTMLButtonElement & { disabled: boolean }
  createBtn.disabled = !configured || S.r2InviteCreating
  createBtn.querySelector('button')!.textContent = S.r2InviteCreating ? 'Creating…' : 'Create & copy invite'
  renderFriends()

  window.dispatchEvent(new CustomEvent('ui:sync-height', { detail: true }))
}

export async function refreshR2Stats({ silent = false } = {}) {
  if (!isShareConfigured()) {
    S.r2Stats = null
    S.r2StatsError = null
    S.r2StatsLoading = false
    renderR2()
    return
  }
  if (S.r2StatsLoading) return
  S.r2StatsLoading = true
  S.r2StatsError = null
  renderR2()
  try {
    S.r2Stats = await invoke<R2Stats>('get_r2_stats')
    S.r2StatsError = null
  } catch (e) {
    S.r2Stats = null
    S.r2StatsError = String(e)
    if (!silent) showToast('error', "Couldn't read R2 storage", String(e))
  } finally {
    S.r2StatsLoading = false
    renderR2()
  }
}

export function resetR2Stats() {
  S.r2Stats = null
  S.r2StatsError = null
}

async function setR2Ttl(ttl: number) {
  if (!isShareConfigured() || S.r2TtlSaving) return
  if (S.r2Stats && Number(S.r2Stats.ttl_seconds || 0) === ttl) return
  S.r2TtlSaving = true
  renderR2()
  try {
    const saved = Number(await invoke<number>('set_r2_ttl', { ttlSeconds: ttl }))
    if (S.r2Stats) S.r2Stats.ttl_seconds = saved
    showToast(
      'info',
      saved === 0 ? 'Auto-delete off' : 'Auto-delete updated',
      saved === 0
        ? 'Clips stay in R2 until you delete them.'
        : `Your clips are deleted from R2 after ${fmtTtl(saved)}.`,
    )
  } catch (e) {
    showToast('error', "Couldn't save auto-delete", String(e))
  } finally {
    S.r2TtlSaving = false
    renderR2()
  }
}

async function importR2Invite() {
  const input = document.getElementById('inp-r2-invite') as HTMLInputElement | null
  const invite = (input?.value || '').trim()
  if (!invite) {
    showToast('error', 'Invite code missing', 'Paste the clip-cf: invite code first.')
    return
  }
  const btn = $('btn-r2-import') as unknown as HTMLButtonElement & { disabled: boolean }
  btn.disabled = true
  btn.querySelector('button')!.textContent = 'Connecting…'
  try {
    S.cfg = await invoke<ClipConfig>('import_cf_invite', { invite })
    if (input) input.value = ''
    resetR2Stats()
    S.renderedStatsKey = null
    renderConfig()
    void refreshR2Stats({ silent: true })
    if (S.clipsLoadedOnce) await refreshClips({ silent: true })
    showToast('info', 'Friend invite connected', 'New clips are uploaded to the shared R2 bucket.')
  } catch (e) {
    showToast('error', "Couldn't use invite code", String(e))
  } finally {
    btn.disabled = false
    btn.querySelector('button')!.textContent = 'Connect'
  }
}

async function createR2Invite() {
  if (S.r2Stats?.role !== 'owner' || S.r2InviteCreating) return
  const labelInp = document.getElementById('inp-r2-friend-label') as HTMLInputElement
  const label = (labelInp?.value || '').trim()
  if (!label) {
    showToast('error', 'Friend name missing', 'Enter a name for the invite.')
    labelInp?.focus()
    return
  }
  const quotaEl = $('sel-r2-friend-quota') as unknown as { value: string | null }
  const quotaBytes = Number(quotaEl.value || 0)
  S.r2InviteCreating = true
  renderR2()
  try {
    const friend = await invoke<Friend>('create_r2_invite', { label, quotaBytes })
    if (labelInp) labelInp.value = ''
    showToast(
      'info',
      'Invite copied',
      `Send ${friend?.label || label} the invite code — it's on your clipboard.`,
    )
    await refreshR2Stats({ silent: true })
  } catch (e) {
    showToast('error', "Couldn't create invite", String(e))
  } finally {
    S.r2InviteCreating = false
    renderR2()
  }
}

export function openR2RevokeModal(friend: Friend): Promise<boolean> {
  if (!friend) return Promise.resolve(false)
  return askConfirm({
    title: `Revoke ${friend.label || 'this friend'}?`,
    subtitle: friendMeta(friend),
    body: ['This friend can no longer upload clips with the invite code.'],
    checkbox: {
      id: 'chk-r2-revoke-delete',
      label: "Also delete this friend's clips from R2",
    },
    confirmLabel: 'Revoke',
    agentConfirm: `Revokes the invite for ${friend.label || 'this friend'}`,
    run: async () => {
      const checkbox = $('chk-r2-revoke-delete') as unknown as { checked: boolean } | null
      const deleteClips = Boolean(checkbox?.checked)
      S.r2Revoking = true
      try {
        const res = await invoke<RevokeResult>('revoke_r2_invite', { id: friend.id, deleteClips })
        const deleted = Number(res?.deleted_clips || 0)
        showToast(
          'info',
          `Revoked ${friend.label || 'the invite'}`,
          deleteClips ? `Deleted ${plural(deleted, 'clip', 'clips')} from R2.` : 'Their clips stay in R2.',
        )
        await refreshR2Stats({ silent: true })
        if (deleteClips && S.clipsLoadedOnce) await refreshClips({ silent: true })
      } finally {
        S.r2Revoking = false
        renderR2()
      }
    },
  })
}

export function openR2PurgeModal(scope: 'mine' | 'all'): Promise<boolean> {
  if (!isShareConfigured() || S.r2Purging) return Promise.resolve(false)
  S.r2PurgeScope = scope
  if (!S.r2Stats) {
    return refreshR2Stats().then(() => openR2PurgeModal(scope))
  }
  const isOwner = S.r2Stats.role === 'owner'
  const mine = scope === 'mine'
  const clips = mine ? Number(S.r2Stats.clip_count || 0) : Number(S.r2Stats.bucket_clip_count || 0)
  const bytes = mine ? Number(S.r2Stats.used_bytes || 0) : Number(S.r2Stats.bucket_used_bytes || 0)

  return askConfirm({
    title: mine ? 'Delete my clips in R2?' : "Delete everybody's clips in R2?",
    subtitle: mine
      ? `You: ${plural(clips, 'clip', 'clips')} · ${fmtBytes(bytes)}`
      : `Bucket total: ${plural(clips, 'clip', 'clips')} · ${fmtBytes(bytes)}`,
    body: [
      mine
        ? `Your clips are deleted from R2 and their cached share links stop working.${
            isOwner ? " Your friends' clips stay untouched." : ''
          }`
        : 'Every clip in your Cloudflare R2 bucket is deleted — including clips your friends uploaded — and the cached share links stop working.',
      'The .mp4 files in your clips folder on this PC are not touched.',
    ],
    confirmLabel: mine ? 'Delete mine' : "Delete everybody's",
    agentConfirm: mine
      ? 'Deletes your clips stored in Cloudflare R2'
      : "Deletes everybody's clips stored in Cloudflare R2",
    run: async () => {
      S.r2Purging = true
      try {
        const res = await invoke<PurgeResult>('delete_all_r2_clips', { scope })
        const deleted = Number(res?.deleted_objects || 0)
        showToast(
          'info',
          deleted === 1 ? 'Deleted 1 object from R2' : `Deleted ${fmtCount(deleted)} objects from R2`,
          scope === 'all'
            ? 'Cached share links were cleared; local .mp4 files are untouched.'
            : 'Your cached share links were cleared; local .mp4 files are untouched.',
        )
        await refreshR2Stats({ silent: true })
        if (S.clipsLoadedOnce) await refreshClips({ silent: true })
      } finally {
        S.r2Purging = false
        renderR2()
      }
    },
  })
}

async function disconnectR2() {
  if (!r2ConnectedAny()) return
  const btn = $('btn-r2-disconnect') as unknown as HTMLButtonElement & { disabled: boolean }
  btn.disabled = true
  btn.querySelector('button')!.textContent = 'Disconnecting…'
  try {
    S.cfg = await invoke<ClipConfig>('disconnect_r2')
    resetR2Stats()
    S.renderedStatsKey = null
    renderConfig()
    showToast(
      'info',
      'Disconnected from Cloudflare R2',
      'Clips in R2 and cached share links were left untouched.',
    )
  } catch (e) {
    showToast('error', "Couldn't disconnect", String(e))
  } finally {
    btn.querySelector('button')!.textContent = 'Disconnect'
    renderR2()
  }
}

export function wireCloudflare() {
  $('btn-r2-refresh').addEventListener('action', () => void refreshR2Stats())
  $('btn-r2-disconnect').addEventListener('action', disconnectR2)
  $('btn-r2-import').addEventListener('action', importR2Invite)
  document.getElementById('inp-r2-invite')?.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault()
      void importR2Invite()
    }
  })
  $('seg-r2-ttl').addEventListener('valuechange', (e) => {
    const { value } = (e as CustomEvent<{ value: string | null; reason: string; source?: string }>).detail
    if (isOwnRender((e as CustomEvent).detail) || value == null) return
    void setR2Ttl(Number(value))
  })
  $('btn-r2-delete-mine').addEventListener('action', () => void openR2PurgeModal('mine'))
  $('btn-r2-delete-all').addEventListener('action', () => void openR2PurgeModal('all'))

  $('btn-r2-create-invite').addEventListener('action', createR2Invite)
  document.getElementById('inp-r2-friend-label')?.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault()
      void createR2Invite()
    }
  })
}
