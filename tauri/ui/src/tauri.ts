export type UnlistenFn = () => void

export interface TauriWindow {
  isMaximized(): Promise<boolean>
  minimize(): Promise<void>
  close(): Promise<void>
  onResized(handler: () => void): Promise<UnlistenFn>
}

interface TauriGlobal {
  core: { invoke: (cmd: string, args?: Record<string, unknown>) => Promise<unknown> }
  event: {
    listen: (name: string, cb: (event: { payload: unknown }) => void) => Promise<UnlistenFn>
  }
  window: { getCurrentWindow: () => TauriWindow }
}

function api(): TauriGlobal | null {
  return (globalThis as { __TAURI__?: TauriGlobal }).__TAURI__ ?? null
}

export async function invoke<T = unknown>(
  cmd: string,
  args?: Record<string, unknown>,
): Promise<T> {
  const t = api()
  if (!t) throw new Error(`${cmd}: not running inside Tauri`)
  return (await t.core.invoke(cmd, args)) as T
}

export async function listen(
  name: string,
  handler: (payload: unknown) => void,
): Promise<UnlistenFn> {
  const t = api()
  if (!t) return () => {}
  return t.event.listen(name, (event) => handler(event.payload))
}

const stubWindow: TauriWindow = {
  isMaximized: async () => false,
  minimize: async () => {},
  close: async () => {},
  onResized: async () => () => {},
}

export function currentWindow(): TauriWindow {
  return api()?.window.getCurrentWindow() ?? stubWindow
}
