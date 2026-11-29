import { afterEach } from 'vitest'

declare global {
  // eslint-disable-next-line no-var
  var __UI_SDK_STRICT__: boolean | undefined
}
globalThis.__UI_SDK_STRICT__ = true

HTMLElement.prototype.showPopover = function () {}
HTMLElement.prototype.hidePopover = function () {}
Element.prototype.getAnimations = () => []
Element.prototype.scrollIntoView = function () {}
Element.prototype.checkVisibility = () => true
Element.prototype.getClientRects = () => [] as unknown as DOMRectList
document.elementFromPoint = () => null
document.elementsFromPoint = () => []

globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
} as unknown as typeof ResizeObserver

globalThis.IntersectionObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
  takeRecords() {
    return []
  }
} as unknown as typeof IntersectionObserver

if (!globalThis.requestAnimationFrame) {
  globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) =>
    setTimeout(() => cb(performance.now()), 0) as unknown as number) as typeof requestAnimationFrame
}

if (!window.matchMedia) {
  window.matchMedia = ((query: string) =>
    ({
      matches: false,
      media: query,
      onchange: null,
      addListener() {},
      removeListener() {},
      addEventListener() {},
      removeEventListener() {},
      dispatchEvent: () => false,
    }) as MediaQueryList) as typeof window.matchMedia
}

// Form-associated custom elements need the parts jsdom's attachInternals leaves out.
const originalAttachInternals = HTMLElement.prototype.attachInternals
const wrappedAttachInternals = function (this: HTMLElement) {
  const internals = originalAttachInternals.call(this) as unknown as Record<string, unknown>
  internals.setFormValue ??= () => {}
  internals.setValidity ??= () => {}
  internals.checkValidity ??= () => true
  internals.reportValidity ??= () => true
  internals.states ??= new Set()
  return internals
}
HTMLElement.prototype.attachInternals =
  wrappedAttachInternals as unknown as typeof HTMLElement.prototype.attachInternals

document.head.append(
  Object.assign(document.createElement('style'), {
    textContent: '[popover] { display: block !important }',
  }),
)

afterEach(() => {
  document.body.replaceChildren()
})
