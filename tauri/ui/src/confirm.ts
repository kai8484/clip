import { createConfirm } from '@ui-sdk/web/alert-dialog'
import type { UiAlertDialogElement } from '@ui-sdk/web/alert-dialog'
import { $ } from './state'
import { showToast } from './toasts'

export interface ConfirmPayload {
  title: string
  subtitle?: string
  body: string[]
  checkbox?: { id: string; label: string; checked?: boolean }
  confirmLabel: string
  agentConfirm: string
  run: (event: Event | undefined) => Promise<void>
}

const confirm = createConfirm<ConfirmPayload>()
let current: ConfirmPayload | null = null

export function wireConfirmDialog() {
  const dialog = $('modal-confirm') as UiAlertDialogElement<ConfirmPayload>
  dialog.controller = confirm.controller
  dialog.addEventListener('payloadchange', (event) => {
    const payload = event.detail.value as ConfirmPayload | undefined
    current = payload ?? null
    $('modal-confirm-title').textContent = payload?.title ?? ''
    $('modal-confirm-subtitle').textContent = payload?.subtitle ?? ''
    const body = $('modal-confirm-body')
    body.replaceChildren()
    if (payload) {
      payload.body.forEach((line, i) => {
        if (i > 0) {
          body.appendChild(document.createElement('br'))
          body.appendChild(document.createElement('br'))
        }
        body.appendChild(document.createTextNode(line))
      })
      if (payload.checkbox) {
        const label = document.createElement('label')
        label.className = 'modal-check'
        const box = document.createElement('ui-checkbox')
        box.id = payload.checkbox.id
        box.setAttribute('aria-label', payload.checkbox.label)
        if (payload.checkbox.checked) box.setAttribute('default-checked', '')
        box.innerHTML =
          '<ui-checkbox-indicator><svg viewBox="0 0 16 16" fill="none" aria-hidden="true"><path d="M3 8.2L6.4 11.5L13 4.8" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" /></svg></ui-checkbox-indicator>'
        const text = document.createElement('span')
        text.textContent = payload.checkbox.label
        label.append(box, text)
        body.appendChild(label)
      }
    }
    const confirmPart = $('btn-confirm-confirm')
    confirmPart.querySelector('button')!.textContent = payload?.confirmLabel ?? 'Delete'
    if (payload?.agentConfirm) confirmPart.setAttribute('data-agent-confirm', payload.agentConfirm)
    else confirmPart.removeAttribute('data-agent-confirm')
  })

  $('btn-confirm-confirm').addEventListener('action', (event) => {
    const payload = current
    if (!payload) return
    const running = payload.run(event)
    ;(event as CustomEvent<{ waitUntil: (p: Promise<unknown>) => void }>).detail.waitUntil(running)
    running.catch((e) => showToast('error', payload.title, String(e)))
  })
}

export function askConfirm(payload: ConfirmPayload): Promise<boolean> {
  return confirm(payload)
}
