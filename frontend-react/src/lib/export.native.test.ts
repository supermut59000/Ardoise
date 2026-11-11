import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'

const nativeMock = vi.hoisted(() => ({ isNative: true, documentsDenied: false }))
const fsMock = vi.hoisted(() => ({
  writeFile: vi.fn(async (opts: { path: string; directory: string }) => {
    if (opts.directory === 'Documents' && nativeMock.documentsDenied) throw new Error('EACCES')
    return { uri: `file:///app/${opts.directory}/${opts.path}` }
  }),
}))
const shareMock = vi.hoisted(() => ({ share: vi.fn(async () => {}) }))

vi.mock('@capacitor/core', () => ({ Capacitor: { isNativePlatform: () => nativeMock.isNative } }))
vi.mock('@capacitor/filesystem', () => ({
  Filesystem: fsMock,
  Directory: { Documents: 'Documents', Data: 'Data' },
}))
vi.mock('@capacitor/share', () => ({ Share: shareMock }))

import { exportAllJson } from './export'

beforeEach(() => {
  nativeMock.isNative = true
  nativeMock.documentsDenied = false
  vi.clearAllMocks()
})

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('export dans l app native (WebView)', () => {
  it('ecrit dans Documents puis ouvre le Share sheet (le bouton ne doit plus etre muet)', async () => {
    const createObjectURL = vi.fn()
    vi.stubGlobal('URL', { ...URL, createObjectURL })

    await exportAllJson()

    expect(fsMock.writeFile).toHaveBeenCalledWith(
      expect.objectContaining({
        directory: 'Documents',
        data: expect.stringContaining('"app": "ardoise"'),
      }),
    )
    expect(shareMock.share).toHaveBeenCalledWith({
      title: 'Ardoise — export',
      url: 'file:///app/Documents/ardoise-tout-2026-11-11.json',
      dialogTitle: 'Enregistrer l’export',
    })
    // L'ancre blob, inutilisable en WebView, n'est plus utilisee sur native.
    expect(createObjectURL).not.toHaveBeenCalled()
  })

  it('retombe sur Directory.Data quand Documents est refuse (aucune permission requise)', async () => {
    nativeMock.documentsDenied = true
    await exportAllJson()
    const dirs = fsMock.writeFile.mock.calls.map((c) => (c[0] as { directory: string }).directory)
    expect(dirs).toEqual(['Documents', 'Data'])
    expect(shareMock.share).toHaveBeenCalledWith(
      expect.objectContaining({ url: 'file:///app/Data/ardoise-tout-2026-11-11.json' }),
    )
  })

  it('un echec d ecriture remonte a l appelant (le toast, pas un bouton muet)', async () => {
    nativeMock.documentsDenied = true
    fsMock.writeFile.mockRejectedValueOnce(new Error('Documents refuse'))
    fsMock.writeFile.mockRejectedValueOnce(new Error('disque plein'))
    await expect(exportAllJson()).rejects.toThrow('disque plein')
    expect(shareMock.share).not.toHaveBeenCalled()
  })
})
