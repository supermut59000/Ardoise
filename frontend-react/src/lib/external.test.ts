// @vitest-environment jsdom
import { describe, it, expect, vi, afterEach } from 'vitest'
import { openExternalUrl, privacyUrl } from './external'

const nativeMock = vi.hoisted(() => ({ isNative: false }))
const browserMock = vi.hoisted(() => ({ open: vi.fn(async () => {}) }))

vi.mock('@capacitor/core', () => ({
  Capacitor: { isNativePlatform: () => nativeMock.isNative },
  CapacitorHttp: { request: vi.fn() },
}))
vi.mock('@capacitor/browser', () => ({ Browser: browserMock }))

afterEach(() => {
  nativeMock.isNative = false
  browserMock.open.mockClear()
  vi.unstubAllGlobals()
  vi.unstubAllEnvs()
})

describe('privacyUrl', () => {
  it('web build (same-origin API): a relative page on the same site', () => {
    expect(privacyUrl('/api/v1')).toBe('/privacy.html')
  })

  it('mobile build: the ORIGIN of the API, never https://localhost', () => {
    // Dans la WebView l'app vit sur https://localhost : un lien relatif y
    // pointerait une page qui n'existe pas.
    expect(privacyUrl('https://Ardoise.ouiouibaguette.fr/api/v1')).toBe(
      'https://ardoise.ouiouibaguette.fr/privacy.html',
    )
    expect(privacyUrl('http://10.0.2.2:8065/api/v1')).toBe('http://10.0.2.2:8065/privacy.html')
  })

  it('an explicit VITE_PRIVACY_URL wins', () => {
    vi.stubEnv('VITE_PRIVACY_URL', 'https://example.org/confidentialite')
    expect(privacyUrl('https://Ardoise.ouiouibaguette.fr/api/v1')).toBe(
      'https://example.org/confidentialite',
    )
  })

  it('an unusable API base still yields the relative page (no crash)', () => {
    expect(privacyUrl('https://')).toBe('/privacy.html')
  })
})

describe('openExternalUrl', () => {
  it('web: a plain new tab', async () => {
    const open = vi.fn()
    vi.stubGlobal('open', open)
    await openExternalUrl('https://example.org/privacy.html')
    expect(open).toHaveBeenCalledWith('https://example.org/privacy.html', '_blank', 'noopener')
    expect(browserMock.open).not.toHaveBeenCalled()
  })

  it('native: Chrome Custom Tab, with the requested presentation', async () => {
    nativeMock.isNative = true
    const open = vi.fn()
    vi.stubGlobal('open', open)
    await openExternalUrl('https://ardoise.ouiouibaguette.fr/privacy.html', 'fullscreen')
    expect(browserMock.open).toHaveBeenCalledWith({
      url: 'https://ardoise.ouiouibaguette.fr/privacy.html',
      presentationStyle: 'fullscreen',
    })
    expect(open).not.toHaveBeenCalled()
  })

  it('an empty url opens nothing (a build can disable the link)', async () => {
    nativeMock.isNative = true
    await openExternalUrl('')
    expect(browserMock.open).not.toHaveBeenCalled()
  })
})
