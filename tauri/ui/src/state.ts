import type {
  Clip,
  ClipConfig,
  RecorderState,
  R2Stats,
  SetupState,
  UpdateStatus,
} from './types'

export const R2_FREE_TIER_FALLBACK = 1e10
export const R2_TTL_CAPTION_OWNER =
  'Applies only to your clips in R2: expired clips stop loading right away, and an hourly sweep deletes them.'
export const R2_TTL_CAPTION_FRIEND =
  "Applies only to your clips in R2 \u2014 does not change the owner's or other friends' settings."

export const S = {
  activeTab: 'clips' as 'clips' | 'settings' | 'cloudflare',
  cfg: null as ClipConfig | null,
  recState: null as RecorderState | null,
  mics: [] as { id: string; name: string }[],
  micsLoaded: false,
  capturingHotkey: false,
  uiReady: false,
  resizeToken: 0,
  activeFitHeight: null as number | null,
  heightVerifyToken: 0,
  wasMaximized: false,
  setupState: null as SetupState | null,
  installing: false,
  updateStatus: null as UpdateStatus | null,
  updateBusy: false,

  clips: [] as Clip[],
  clipsLoadedOnce: false,
  clipsLoadedDir: null as string | null,
  selectMode: false,
  selectedClipPaths: new Set<string>(),
  selectionAnchorIdx: null as number | null,
  cardMap: new Map<string, HTMLElement>(),
  sharingPaths: new Set<string>(),

  r2Stats: null as R2Stats | null,
  r2StatsError: null as string | null,
  r2StatsLoading: false,
  r2TtlSaving: false,
  r2Purging: false,
  r2PurgeScope: 'mine' as 'mine' | 'all',
  r2InviteCreating: false,
  r2Revoking: false,
  renderedShareConfig: null as string | null,
  renderedStatsKey: null as string | null,
}

export const $ = <T extends HTMLElement = HTMLElement>(id: string): T =>
  document.getElementById(id) as T

// A programmatic value write reports `imperative`; an agent's write reports `agent`.
export function isOwnRender(details: { reason?: string; source?: string }): boolean {
  return details.reason === 'imperative' && details.source !== 'agent'
}

export function q<T extends Element = Element>(selector: string): T | null {
  return document.querySelector<T>(selector)
}

export function qa<T extends Element = Element>(selector: string): T[] {
  return Array.from(document.querySelectorAll<T>(selector))
}
