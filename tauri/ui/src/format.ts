export function fmtSecs(s: number): string {
  const m = Math.floor(s / 60)
  const rem = s % 60
  if (m === 0) return `${rem} s`
  if (rem === 0) return `${m} min`
  return `${m} min ${rem} s`
}

export function fmtCount(n: number): string {
  return Number(n || 0).toLocaleString('en-US')
}

export function fmtBytes(b: number): string {
  const n = Number(b || 0)
  if (n >= 1e9) return `${(n / 1e9).toFixed(2)} GB`
  if (n >= 1e6) return `${Math.max(1, Math.round(n / 1e6))} MB`
  if (n >= 1e3) return `${Math.max(1, Math.round(n / 1e3))} KB`
  return `${n} B`
}

export function fmtDurationMs(ms: number | null | undefined): string | null {
  if (ms == null || !Number.isFinite(ms)) return null
  const totalSecs = Math.max(0, Math.round(ms / 1000))
  const h = Math.floor(totalSecs / 3600)
  const m = Math.floor((totalSecs % 3600) / 60)
  const s = totalSecs % 60
  if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`
  return `${m}:${String(s).padStart(2, '0')}`
}

export function fmtShortDate(ms: number): string {
  if (!ms) return ''
  try {
    return new Date(ms).toLocaleDateString('en-US', { month: 'short', day: 'numeric' })
  } catch {
    return ''
  }
}

export function fmtStorageSize(bytes: number): string {
  const n = Math.max(0, Number(bytes || 0))
  if (n >= 1e9) {
    const gb = n / 1e9
    return `${Number.isInteger(gb) ? gb : gb.toFixed(2)} GB`
  }
  return fmtBytes(n)
}

export function fmtTtl(seconds: number): string {
  const s = Math.max(0, Number(seconds || 0))
  if (s === 0) return 'Never'
  if (s % 86400 === 0) return `${s / 86400} d`
  if (s % 3600 === 0) return `${s / 3600} h`
  return `${Math.max(1, Math.round(s / 60))} min`
}

export function plural(n: number, one: string, many: string): string {
  return `${fmtCount(n)} ${Number(n) === 1 ? one : many}`
}
