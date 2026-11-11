// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { handleBackButton, hasOpenOverlay, registerBackButton } from './back-button'

const nativeMock = vi.hoisted(() => ({ isNative: false }))
const appMock = vi.hoisted(() => ({ minimizeApp: vi.fn(async () => {}), addListener: vi.fn() }))

vi.mock('@capacitor/core', () => ({ Capacitor: { isNativePlatform: () => nativeMock.isNative } }))
vi.mock('@capacitor/app', () => ({ App: appMock }))

function mountOverlay(state: 'open' | 'closed' = 'open'): HTMLElement {
  const el = document.createElement('div')
  el.setAttribute('role', 'dialog')
  el.setAttribute('data-state', state)
  document.body.appendChild(el)
  return el
}

beforeEach(() => {
  document.body.innerHTML = ''
  nativeMock.isNative = false
  vi.clearAllMocks()
})

afterEach(() => {
  document.body.innerHTML = ''
  vi.unstubAllGlobals()
})

describe('hasOpenOverlay', () => {
  it('voit un dialogue Radix monte (data-state="open")', () => {
    expect(hasOpenOverlay()).toBe(false)
    mountOverlay('open')
    expect(hasOpenOverlay()).toBe(true)
  })

  it('ignore un dialogue ferme (donc un BACK ne "ferme" rien)', () => {
    mountOverlay('closed')
    expect(hasOpenOverlay()).toBe(false)
  })

  it('voit aussi le menu du header (Radix DropdownMenu = role=menu)', () => {
    const menu = document.createElement('div')
    menu.setAttribute('role', 'menu')
    menu.setAttribute('data-state', 'open')
    document.body.appendChild(menu)
    expect(hasOpenOverlay()).toBe(true)
  })
})

describe('handleBackButton', () => {
  it('1) BACK sur un overlay ouvert = Escape : le dialogue se ferme lui-meme', async () => {
    // On échte un Radix : un listener document keydown qui ferme le dialogue.
    const seen: string[] = []
    document.addEventListener('keydown', (e) => seen.push(e.key))
    mountOverlay('open')

    const outcome = await handleBackButton()

    expect(outcome).toBe('closed-overlay')
    expect(seen).toEqual(['Escape'])
    expect(appMock.minimizeApp).not.toHaveBeenCalled()
  })

  it('2) sans overlay, BACK remonte dans l app (history.back)', async () => {
    const back = vi.fn()
    vi.stubGlobal('history', { length: 3, back })
    const outcome = await handleBackButton()
    expect(outcome).toBe('navigated-back')
    expect(back).toHaveBeenCalledTimes(1)
    expect(appMock.minimizeApp).not.toHaveBeenCalled()
  })

  it('3) a la racine sans overlay, BACK minimise l app au lieu de la fermer', async () => {
    const back = vi.fn()
    vi.stubGlobal('history', { length: 1, back })
    const outcome = await handleBackButton()
    expect(outcome).toBe('minimized')
    expect(back).not.toHaveBeenCalled()
    expect(appMock.minimizeApp).toHaveBeenCalledTimes(1)
  })
})

describe('registerBackButton', () => {
  it('ne rien faire sur le web (le navigateur a son propre bouton)', () => {
    nativeMock.isNative = false
    registerBackButton()
    expect(appMock.addListener).not.toHaveBeenCalled()
  })

  it('sur native, enregistrer le listener bouton BACK', async () => {
    nativeMock.isNative = true
    registerBackButton()
    await new Promise((r) => setTimeout(r, 0)) // import dynamique
    expect(appMock.addListener).toHaveBeenCalledWith('backButton', expect.any(Function))
  })
})
