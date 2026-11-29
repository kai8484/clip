export type Codec = 'h264' | 'hevc'
export type CaptureMode = 'games' | 'screen'

export interface ClipConfig {
  output_dir: string
  seconds: number
  bitrate_mbps: number
  fps: number
  max_height: number
  codec: Codec
  capture_mode: CaptureMode
  game_audio: boolean
  game_volume: number
  desktop_audio: boolean
  desktop_volume: number
  mic_audio: boolean
  mic_volume: number
  mic_device: string
  sound_on_save: boolean
  sound_volume: number
  share_url: string
  has_share_key: boolean
}

export interface RecorderState {
  running: boolean
  error: string | null
  idle_waiting: boolean
  enabled: boolean
  hotkey_label: string
  seconds: number
  ram_mb: number
  clips_count: number
  autostart: boolean
}

export interface Clip {
  path: string
  file_name: string
  display_name: string
  stem: string
  ext: string
  size_bytes: number
  modified_ms: number
  height?: number
  duration_ms?: number
  uploading?: boolean
  uploaded_url?: string | null
}

export interface ClipPreview {
  thumb_url?: string
  height?: number
  duration_ms?: number
}

export interface DeleteResult {
  deleted: string[]
  failed: { name: string; error: string }[]
}

export interface ShareResult {
  copied?: boolean
  url?: string | null
}

export interface Mic {
  id: string
  name: string
}

export interface Friend {
  id: string
  label: string
  used_bytes: number
  quota_bytes: number
  clip_count: number
  object_count?: number
  ttl_seconds: number
}

export interface R2Stats {
  role: 'owner' | 'friend'
  used_bytes: number
  bucket_used_bytes: number
  free_tier_bytes: number
  clip_count: number
  object_count?: number
  bucket_clip_count: number
  quota_bytes?: number
  ttl_seconds: number
  label?: string
  friends?: Friend[]
}

export interface SetupState {
  needs_setup: boolean
  default_install_dir: string
}

export interface InstallResult {
  install_dir: string
  relaunched?: boolean
}

export type UpdatePhase =
  | 'idle'
  | 'checking'
  | 'up_to_date'
  | 'available'
  | 'downloading'
  | 'ready'
  | 'error'

export interface UpdateStatus {
  phase: UpdatePhase
  current_version?: string
  latest_version?: string
  error?: string | null
}

export interface FolderPickResult {
  output_dir: string
}

export interface RevokeResult {
  deleted_clips?: number
}

export interface PurgeResult {
  deleted_objects?: number
}

export type ToastKind = 'info' | 'warn' | 'error'
