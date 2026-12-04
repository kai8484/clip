import { beforeEach, expect, test, vi } from 'vitest'
import { createAgent } from '@ui-sdk/web/agent'
import './components'
import { shellMarkup } from './template'
import { init } from './app'
import { openDeleteModal, openRenameModal } from './modals'
import type { Clip, ClipConfig, R2Stats } from './types'

const invoke = vi.fn()
const listen = vi.fn()

vi.mock('./tauri', () => ({
  invoke: (cmd: string, args?: Record<string, unknown>) => invoke(cmd, args),
  listen: (name: string, handler: (payload: unknown) => void) => listen(name, handler),
  currentWindow: () => ({
    isMaximized: async () => false,
    minimize: async () => {},
    close: async () => {},
    onResized: async () => () => {},
  }),
}))

const baseCfg: ClipConfig = {
  output_dir: 'C:\\Users\\kai\\Videos\\clips',
  seconds: 30,
  bitrate_mbps: 12,
  fps: 60,
  max_height: 1080,
  capture_mode: 'games',
  game_audio: true,
  game_volume: 80,
  desktop_audio: true,
  desktop_volume: 70,
  mic_audio: false,
  mic_volume: 100,
  mic_device: '',
  sound_on_save: true,
  sound_volume: 60,
  share_url: '',
  has_share_key: false,
}

const recState = {
  running: true,
  error: null,
  idle_waiting: false,
  enabled: true,
  hotkey_label: 'F9',
  seconds: 30,
  ram_mb: 210,
  clips_count: 2,
  autostart: false,
}

const clips: Clip[] = [
  {
    path: 'C:\\clips\\boss fight.mp4',
    file_name: 'boss fight.mp4',
    display_name: 'boss fight',
    stem: 'boss fight',
    ext: 'mp4',
    size_bytes: 24_000_000,
    modified_ms: Date.parse('2025-01-15T10:00:00Z'),
    height: 1080,
    duration_ms: 42_000,
  },
  {
    path: 'C:\\clips\\ace.mp4',
    file_name: 'ace.mp4',
    display_name: 'ace',
    stem: 'ace',
    ext: 'mp4',
    size_bytes: 12_000_000,
    modified_ms: Date.parse('2025-01-16T11:30:00Z'),
    height: 720,
    duration_ms: 15_000,
  },
]

const r2OwnerStats: R2Stats = {
  role: 'owner',
  used_bytes: 240_000_000,
  bucket_used_bytes: 480_000_000,
  free_tier_bytes: 10_000_000_000,
  clip_count: 2,
  object_count: 2,
  bucket_clip_count: 4,
  ttl_seconds: 604800,
  friends: [
    {
      id: 'fr-1',
      label: 'Alice',
      used_bytes: 240_000_000,
      quota_bytes: 1_000_000_000,
      clip_count: 2,
      ttl_seconds: 604800,
    },
  ],
}

const M = {
  cfg: { ...baseCfg },
  clips: clips.map((c) => ({ ...c })),
  rec: { ...recState },
  needsSetup: false,
  r2: r2OwnerStats as R2Stats | null,
}

async function defaultInvoke(cmd: string, args?: Record<string, unknown>): Promise<unknown> {
  switch (cmd) {
    case 'get_setup_state':
      return { needs_setup: M.needsSetup, default_install_dir: 'C:\\Users\\kai\\AppData\\Local\\Programs\\clip' }
    case 'get_config':
      return { ...M.cfg }
    case 'set_config':
      M.cfg = { ...(args as unknown as { cfg: ClipConfig }).cfg }
      return { ...M.cfg }
    case 'recorder_state':
      return { ...M.rec }
    case 'list_clips':
      return M.clips.map((c) => ({ ...c }))
    case 'get_update_status':
      return { phase: 'up_to_date', current_version: '0.1.13' }
    case 'list_mics':
      return [{ id: 'mic-1', name: 'Test Microphone' }]
    case 'set_mic_device':
      M.cfg.mic_device = String(args?.deviceId ?? '')
      return { ...M.cfg }
    case 'set_share_key':
      M.cfg.has_share_key = Boolean(String(args?.shareKey ?? ''))
      return { ...M.cfg }
    case 'set_autostart':
      return Boolean(args?.on)
    case 'delete_clips': {
      const paths = (args?.paths as string[]) ?? []
      M.clips = M.clips.filter((c) => !paths.includes(c.path))
      return { deleted: [...paths], failed: [] }
    }
    case 'rename_clip': {
      const path = String(args?.path)
      const stem = String(args?.newName)
      const clip = M.clips.find((c) => c.path === path)
      if (clip) {
        clip.display_name = stem
        clip.stem = stem
        clip.file_name = `${stem}.${clip.ext}`
      }
      return clip ? { ...clip } : M.clips[0]
    }
    case 'get_r2_stats':
      return M.r2 ? { ...M.r2 } : null
    case 'set_r2_ttl':
      return Number(args?.ttlSeconds ?? 0)
    case 'delete_all_r2_clips':
      return { deleted_objects: 3 }
    case 'revoke_r2_invite':
      return { deleted_clips: 2 }
    case 'create_r2_invite':
      return { id: 'fr-2', label: String(args?.label), used_bytes: 0, quota_bytes: Number(args?.quotaBytes ?? 0), clip_count: 0, ttl_seconds: 604800 }
    case 'import_cf_invite':
    case 'disconnect_r2':
      M.cfg.share_url = 'https://clips.example.com'
      M.cfg.has_share_key = cmd === 'import_cf_invite'
      return { ...M.cfg }
    case 'install_app':
      return { install_dir: String(args?.installDir), relaunched: false }
    case 'share_clip': {
      const path = String(args?.path ?? '')
      const clip = M.clips.find((c) => c.path === path)
      return {
        url: clip?.uploaded_url || 'https://clips.example.com/shared.mp4',
        copied: true,
      }
    }
    default:
      return undefined
  }
}

async function boot(overrides?: Partial<typeof M>) {
  Object.assign(M, {
    cfg: { ...baseCfg },
    clips: clips.map((c) => ({ ...c })),
    rec: { ...recState },
    needsSetup: false,
    r2: r2OwnerStats,
  }, overrides)
  invoke.mockReset()
  listen.mockReset()
  invoke.mockImplementation(defaultInvoke)
  listen.mockResolvedValue(() => {})
  document.body.innerHTML = '<div id="app"></div>'
  document.getElementById('app')!.innerHTML = shellMarkup()
  await init()
}

function switchTab(name: string) {
  // jsdom custom elements don't fire valuechange on property writes; go through the tab button.
  document.querySelector<HTMLButtonElement>(`ui-tabs-tab[value="${name}"] button`)!.click()
}

const flush = () => new Promise((r) => setTimeout(r, 0))

function confirmButton(): HTMLButtonElement {
  return document.querySelector<HTMLButtonElement>('#btn-confirm-confirm-btn')!
}

beforeEach(() => {
  document.body.replaceChildren()
})

test('initial load lists clips, renders the gallery and reads recorder state', async () => {
  await boot()
  expect(invoke).toHaveBeenCalledWith('get_config', undefined)
  expect(invoke).toHaveBeenCalledWith('recorder_state', undefined)
  expect(invoke).toHaveBeenCalledWith('list_clips', undefined)
  expect(document.querySelectorAll('#clips-grid .clip-card').length).toBe(2)
  expect(document.getElementById('clips-summary')!.textContent).toContain('2 clips')
  expect(document.getElementById('status-text')!.textContent).toBe('Recording')
})

test('startup sizes hidden window before revealing without animated jitter', async () => {
  await boot()
  const heightCalls = invoke.mock.calls.filter(([cmd]) => cmd === 'fit_window_height')
  expect(heightCalls.length).toBeGreaterThan(0)
  expect(heightCalls[0][1]).toMatchObject({ animate: false, rememberHeight: true })
  expect(heightCalls.some(([, args]) => (args as { animate?: boolean }).animate === true)).toBe(false)
  const revealIndex = invoke.mock.calls.findIndex(([cmd]) => cmd === 'reveal_main_window')
  expect(revealIndex).toBeGreaterThan(-1)
  const lastHeightIndex = invoke.mock.calls.map(([cmd]) => cmd).lastIndexOf('fit_window_height')
  expect(revealIndex).toBe(lastHeightIndex + 1)
})

test('changing a setting through the agent commits set_config', async () => {
  await boot()
  switchTab('settings')
  const agent = createAgent()
  const result = await agent.act({
    steps: [
      { ref: 'Frame rate', action: 'setValue', args: ['60'] },
      { ref: 'Clip length', action: 'setValue', args: [60] },
    ],
  })
  expect(result.ok, JSON.stringify(result.error)).toBe(true)
  await vi.waitFor(
    () => {
      const commits = invoke.mock.calls.filter(([cmd]) => cmd === 'set_config')
      expect(commits.length).toBeGreaterThan(0)
      const last = (commits.at(-1)![1] as { cfg: ClipConfig }).cfg
      expect(last.fps).toBe(60)
      expect(last.seconds).toBe(60)
    },
    { timeout: 1000 },
  )
})

test('segmented controls save immediately and recording toggle stays in sync', async () => {
  await boot()
  switchTab('settings')
  const fpsItem = document.querySelector<HTMLElement>('#seg-fps ui-segmented-control-item[value="120"]')!
  fpsItem.click()
  await vi.waitFor(() => {
    const commits = invoke.mock.calls.filter(([cmd]) => cmd === 'set_config')
    expect(commits.length).toBe(1)
    expect((commits[0][1] as { cfg: ClipConfig }).cfg.fps).toBe(120)
  })

  const statusSwitch = document.getElementById('chk-status-enabled') as HTMLElement & { checked: boolean }
  expect(statusSwitch.checked).toBe(true)
  statusSwitch.click()
  await vi.waitFor(() => {
    expect(invoke.mock.calls.filter(([cmd]) => cmd === 'pause_resume').length).toBe(1)
    expect(statusSwitch.checked).toBe(false)
  })
})

test('disabled audio sliders show saved volume values immediately on load', async () => {
  await boot({
    cfg: { ...baseCfg, desktop_audio: false, desktop_volume: 35, mic_audio: false, mic_volume: 42 },
  })
  switchTab('settings')
  expect(document.getElementById('val-desktop-vol')!.textContent).toBe('35 %')
  expect(document.getElementById('val-mic-vol')!.textContent).toBe('42 %')
  await vi.waitFor(() => {
    expect(document.getElementById('slider-desktop-vol')!.hasAttribute('data-disabled')).toBe(true)
  })

  const desktopSwitch = document.getElementById('chk-desktop-audio') as HTMLElement & { checked: boolean }
  desktopSwitch.click()
  await vi.waitFor(() => {
    expect(document.getElementById('slider-desktop-vol')!.hasAttribute('data-disabled')).toBe(false)
  })
  desktopSwitch.click()
  await vi.waitFor(() => {
    expect(document.getElementById('slider-desktop-vol')!.hasAttribute('data-disabled')).toBe(true)
  })
})

test('clicking a clip thumbnail selects the card and there is no card menu button', async () => {
  await boot()
  expect(document.querySelector('.clip-menu-btn')).toBeNull()
  expect(document.querySelector('.clip-check')).toBeNull()
  const card = document.querySelector<HTMLElement>('.clip-card')!
  const thumb = card.querySelector<HTMLElement>('.clip-thumb-wrap')!
  thumb.click()
  expect(card.classList.contains('is-selected')).toBe(true)
  thumb.click()
  expect(card.classList.contains('is-selected')).toBe(false)
})

test('toggling a switch commits immediately and shows the mic picker', async () => {
  await boot()
  switchTab('settings')
  const agent = createAgent()
  const result = await agent.act({ steps: [{ ref: 'Microphone audio', action: 'setChecked', args: [true] }] })
  expect(result.ok, JSON.stringify(result.error)).toBe(true)
  expect(invoke).toHaveBeenCalledWith('list_mics', undefined)
  await vi.waitFor(() => {
    const commits = invoke.mock.calls.filter(([cmd]) => cmd === 'set_config')
    expect((commits.at(-1)?.[1] as { cfg: ClipConfig }).cfg).toMatchObject({ mic_audio: true })
  })
  expect(document.getElementById('row-mic-device')!.classList.contains('is-hidden')).toBe(false)
})

test('rename flow calls rename_clip and refreshes the gallery', async () => {
  await boot()
  const clip = M.clips[0]
  openRenameModal(clip)
  const input = document.getElementById('inp-rename-clip') as HTMLInputElement
  expect(input.value).toBe(clip.stem)
  input.value = 'boss fight remastered'
  document.querySelector<HTMLButtonElement>('#btn-rename-save button')!.click()
  await vi.waitFor(() => {
    expect(invoke).toHaveBeenCalledWith('rename_clip', { path: clip.path, newName: 'boss fight remastered' })
  })
  await vi.waitFor(() => {
    expect(document.querySelector('.clip-title')!.textContent).toBe('boss fight remastered')
  })
})

test('delete flow asks for confirmation and calls delete_clips', async () => {
  await boot()
  openDeleteModal([M.clips[0].path])
  await flush()
  expect(document.getElementById('modal-confirm-title')!.textContent).toBe('Delete this clip?')
  const targetPath = M.clips[0].path
  confirmButton().click()
  await vi.waitFor(() => {
    expect(invoke).toHaveBeenCalledWith('delete_clips', { paths: [targetPath] })
  })
  await vi.waitFor(() => {
    expect(document.querySelectorAll('#clips-grid .clip-card').length).toBe(1)
  })
})

test('R2 purge asks for confirmation and calls delete_all_r2_clips', async () => {
  await boot({ cfg: { ...baseCfg, share_url: 'https://clips.example.com', has_share_key: true } })
  switchTab('cloudflare')
  await flush()
  expect(invoke).toHaveBeenCalledWith('get_r2_stats', undefined)
  document.querySelector<HTMLButtonElement>('#btn-r2-delete-mine button')!.click()
  await flush()
  expect(document.getElementById('modal-confirm-title')!.textContent).toBe('Delete my clips in R2?')
  confirmButton().click()
  await vi.waitFor(() => {
    expect(invoke).toHaveBeenCalledWith('delete_all_r2_clips', { scope: 'mine' })
  })
})

test('revoking a friend invite calls revoke_r2_invite', async () => {
  await boot({ cfg: { ...baseCfg, share_url: 'https://clips.example.com', has_share_key: true } })
  switchTab('cloudflare')
  await vi.waitFor(() => {
    expect(document.querySelectorAll('#r2-friends-list .r2-friend-row').length).toBe(1)
  })
  document.querySelector<HTMLButtonElement>('#r2-friends-list ui-button[data-revoke-id] button')!.click()
  await flush()
  expect(document.getElementById('modal-confirm-title')!.textContent).toBe('Revoke Alice?')
  confirmButton().click()
  await vi.waitFor(() => {
    expect(invoke).toHaveBeenCalledWith('revoke_r2_invite', { id: 'fr-1', deleteClips: false })
  })
})

test('the install wizard installs and then loads the app', async () => {
  await boot({ needsSetup: true })
  const wizard = document.getElementById('modal-install') as unknown as { open?: boolean }
  expect(wizard.open).toBe(true)
  const dir = document.getElementById('inp-install-dir') as HTMLInputElement
  expect(dir.value).toContain('Programs\\clip')
  dir.value = 'C:\\clip custom'
  document.querySelector<HTMLButtonElement>('#btn-install-confirm button')!.click()
  await vi.waitFor(() => {
    expect(invoke).toHaveBeenCalledWith('install_app', {
      installDir: 'C:\\clip custom',
      createShortcut: true,
      startWithWindows: true,
    })
  })
  await vi.waitFor(() => {
    expect((document.getElementById('modal-install') as unknown as { open?: boolean }).open).toBe(false)
  })
  await vi.waitFor(() => {
    expect(invoke).toHaveBeenCalledWith('list_clips', undefined)
  })
})

test('an agent finds and can operate controls across tabs', async () => {
  await boot()
  const agent = createAgent()

  const named = (snapshot: ReturnType<typeof agent.snapshot>) =>
    snapshot.filter((entry) => !entry.offPage && entry.component !== 'more')
  const expectLabels = (wanted: string[]) => {
    const snapshot = named(agent.snapshot())
    for (const entry of snapshot) {
      expect(entry.label, `${entry.component} ${entry.ref} has no name`).toBeTruthy()
    }
    const labels = snapshot.map((entry) => entry.label)
    for (const label of wanted) {
      expect(labels, `${label} is missing from the snapshot`).toContain(label)
    }
  }

  expectLabels(['Sections'])

  switchTab('settings')
  expectLabels([
    'Clip length',
    'Bitrate',
    'Frame rate',
    'Resolution',
    'Capture',
    'Game audio',
    'Desktop audio',
    'Microphone audio',
    'Sound on save',
    'Start with Windows',
    'Share URL',
    'Upload key',
  ])
  const labels = named(agent.snapshot()).map((entry) => entry.label)
  expect(labels).not.toContain('Codec')
  expect(document.getElementById('seg-codec')).toBeNull()

  switchTab('cloudflare')
  expectLabels([
    'Friend invite',
    'Share URL',
    'Upload key',
    'Disconnect',
    'R2 storage used',
    'Auto-delete clips in R2 after',
    "Delete everybody's clips",
  ])

  switchTab('settings')
  const result = await agent.act({
    steps: [
      { ref: 'Resolution', action: 'setValue', args: ['0'] },
      { ref: 'Game audio', action: 'setChecked', args: [false] },
    ],
  })
  expect(result.ok, JSON.stringify(result.error)).toBe(true)
  await vi.waitFor(() => {
    const commits = invoke.mock.calls.filter(([cmd]) => cmd === 'set_config')
    expect((commits.at(-1)?.[1] as { cfg: ClipConfig }).cfg).toMatchObject({ max_height: 0, game_audio: false })
  })
})

test('data-agent-confirm refuses destructive steps until approved', async () => {
  await boot()
  let approve = false
  const agent = createAgent({ allow: (step) => !step.confirm || approve })
  const openQuit = { steps: [{ ref: 'Quit clip', action: 'press' }] }
  const pressExit = () => {
    // The open dialog is named by its title; 'Exit' alone also matches the hidden install
    // wizard's Exit button, so resolve the dialog entry first.
    const dialog = agent.snapshot().find((entry) => entry.component === 'alert-dialog' && entry.open)
    return { steps: [{ ref: dialog!.ref, action: 'press', args: ['Exit'] }] }
  }
  await agent.act(openQuit)
  await vi.waitFor(() => expect(document.getElementById('modal-confirm-title')!.textContent).toBe('Quit clip?'))
  const refused = await agent.act(pressExit())
  expect(refused.ok, JSON.stringify(refused.error)).toBe(false)

  approve = true
  await agent.act(openQuit)
  await vi.waitFor(() => expect(document.getElementById('modal-confirm-title')!.textContent).toBe('Quit clip?'))
  const allowed = await agent.act(pressExit())
  expect(allowed.ok, JSON.stringify(allowed.error)).toBe(true)
  await vi.waitFor(() => {
    expect(invoke).toHaveBeenCalledWith('quit_app', undefined)
  })
})

test('the shared alert dialog renders dynamic copy from its payload', async () => {
  await boot()
  openDeleteModal(M.clips.map((c) => c.path))
  await flush()
  expect(document.getElementById('modal-confirm-title')!.textContent).toBe('Delete 2 clips?')
  const body = document.getElementById('modal-confirm-body')!
  expect(body.textContent).toContain('They go to the Windows Recycle Bin')
  const confirmPart = document.getElementById('btn-confirm-confirm')!
  expect(confirmPart.getAttribute('data-agent-confirm')).toContain('2 clips')
})

test('recording status and toggle live in the clips toolbar only on the clips tab with no footer bar', async () => {
  await boot()
  expect(document.querySelector('.status-bar')).toBeNull()
  expect(document.getElementById('status-hotkey-hint')).toBeNull()
  expect(document.getElementById('status-meta')).toBeNull()
  expect(document.getElementById('subbar-context')).toBeNull()
  expect(document.getElementById('clips-toolbar')!.contains(document.getElementById('status-text'))).toBe(true)
  expect(document.getElementById('clips-toolbar')!.contains(document.getElementById('chk-status-enabled'))).toBe(true)
  expect(document.getElementById('clips-toolbar')!.classList.contains('is-hidden')).toBe(false)

  switchTab('settings')
  expect(document.getElementById('clips-toolbar')!.classList.contains('is-hidden')).toBe(true)

  switchTab('cloudflare')
  expect(document.getElementById('clips-toolbar')!.classList.contains('is-hidden')).toBe(true)
})

test('settings layout keeps two columns of seven and eight cards', async () => {
  await boot({ cfg: { ...baseCfg, mic_audio: true } })
  switchTab('settings')
  const cols = document.querySelectorAll('#page-settings .settings-columns .settings-col')
  expect(cols.length).toBe(2)
  expect(cols[0].querySelectorAll(':scope > .glass-card').length).toBe(7)
  expect(cols[1].querySelectorAll(':scope > .glass-card').length).toBe(8)
  // The mic device picker is the last-but-four card and lives in the right column.
  expect(cols[1].contains(document.getElementById('row-mic-device'))).toBe(true)
})

test('clip action icons use their designed viewBoxes and copy-link feedback resets', async () => {
  await boot({
    cfg: { ...baseCfg, share_url: 'https://clips.example.com', has_share_key: true },
    clips: clips.map((c, i) => (i === 0 ? { ...c, uploaded_url: 'https://clips.example.com/boss-fight.mp4' } : { ...c })),
  })
  const card = document.querySelector<HTMLElement>(`.clip-menu[data-path="${CSS.escape(clips[0].path)}"]`)!
  const shareBtn = card.querySelector<HTMLElement>('.clip-share-btn')!
  expect(shareBtn.querySelector('.share-label')!.textContent).toBe('Copy link')
  expect(shareBtn.querySelector('svg')!.getAttribute('viewBox')).toBe('0 0 12 12')
  const iconSvgs = card.querySelectorAll('.clip-icon-btn svg')
  expect(iconSvgs.length).toBeGreaterThan(0)
  for (const svg of iconSvgs) expect(svg.getAttribute('viewBox')).toBe('0 0 14 14')

  vi.useFakeTimers()
  try {
    shareBtn.querySelector('button')!.click()
    await Promise.resolve()
    await Promise.resolve()
    expect(invoke).toHaveBeenCalledWith('share_clip', { path: clips[0].path })
    expect(shareBtn.querySelector('.share-label')!.textContent).toBe('Link copied')
    expect(shareBtn.classList.contains('is-copied')).toBe(true)

    vi.advanceTimersByTime(1800)
    expect(shareBtn.querySelector('.share-label')!.textContent).toBe('Copy link')
    expect(shareBtn.classList.contains('is-copied')).toBe(false)
  } finally {
    vi.useRealTimers()
  }
})
