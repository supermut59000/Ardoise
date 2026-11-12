import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'

const nativeMock = vi.hoisted(() => ({ isNative: true, documentsDenied: false }))
const fsMock = vi.hoisted(() => ({
  writeFile: vi.fn(async (opts: { path: string; directory: string; encoding?: string }) => {
    if (opts.directory === 'Documents' && nativeMock.documentsDenied) throw new Error('EACCES')
    // Le plugin REEL jette l'erreur quand data est une chaine claire et qu'aucun
    // encoding n'est demande. Le mock reproduit cette regle : sans lui, le test
    // passait sur un export reellement casse (decouvert sur l'emulateur).
    if (!opts.encoding) throw new Error('encoding is required for non-base64 data')
    return { uri: `file:///app/${opts.directory}/${opts.path}` }
  }),
}))
const shareMock = vi.hoisted(() => ({ share: vi.fn(async () => {}) }))

vi.mock('@capacitor/core', () => ({ Capacitor: { isNativePlatform: () => nativeMock.isNative } }))
vi.mock('@capacitor/filesystem', () => ({
  Filesystem: fsMock,
  Directory: { Documents: 'Documents', Data: 'Data' },
  // Sans cette exportation, `Encoding.UTF8` vaut undefined et le test echoue sur
  // une raison technique au lieu de verifier le comportement.
  Encoding: { UTF8: 'utf8' },
}))
vi.mock('@capacitor/share', () => ({ Share: shareMock }))

import { exportAllJson } from './export'
import { todayIso } from './format'

// Le nom du fichier porte la date du jour : le coder en dur faisait echouer le test
// au passage de minuit.
const FILE = `ardoise-tout-${todayIso()}.json`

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
        encoding: 'utf8',
        data: expect.stringContaining('"app": "ardoise"'),
      }),
    )
    expect(shareMock.share).toHaveBeenCalledWith({
      title: 'Ardoise — export',
      url: `file:///app/Documents/${FILE}`,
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
      expect.objectContaining({ url: `file:///app/Data/${FILE}` }),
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
