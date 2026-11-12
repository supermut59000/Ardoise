import { describe, expect, it } from 'vitest'
import { buildAutomaticInvite, isInvitePath, parseAutomaticInvite, parseInviteUrl } from './invite'

describe('liens d’invitation QR (App Links)', () => {
  it('porte le CODE dans le chemin et le jeton dans le fragment', () => {
    // Le chemin est ce qui permet a Android d’ouvrir l’app installee (App Links) ;
    // le fragment, lui, ne part jamais au serveur ni dans les journaux.
    const link = buildAutomaticInvite('https://ardoise.example.com', 'abcd2345', 'sk_g_a key/+?')
    const url = new URL(link)
    expect(url.pathname).toBe('/join/ABCD2345')
    expect(url.search).toBe('')
    expect(parseInviteUrl(link)).toEqual({ joinCode: 'ABCD2345', groupToken: 'sk_g_a key/+?' })
  })

  it('ne met jamais le mot de passe de l’instance dans le lien', () => {
    const link = buildAutomaticInvite('https://ardoise.example.com', 'ABCD2345', 'sk_g_token')
    expect(link.toLowerCase()).not.toContain('apikey')
    expect(link.toLowerCase()).not.toContain('password')
    expect(link).toContain('/join/ABCD2345')
  })

  it('comprend les liens déjà partagés (fragment et query)', () => {
    expect(parseInviteUrl('https://x/#join=ABCD2345&token=sk')).toEqual({ joinCode: 'ABCD2345', groupToken: 'sk' })
    expect(parseInviteUrl('https://x/?join=ABCD2345')).toEqual({ joinCode: 'ABCD2345', groupToken: '' })
    // L’ancienne API reste disponible.
    expect(parseAutomaticInvite('#join=ABCD2345&token=sk')).toEqual({ joinCode: 'ABCD2345', groupToken: 'sk' })
    expect(parseAutomaticInvite('#token=secret')).toBeNull()
  })

  it('lit aussi une URL de lancement native (sans origine absolue)', () => {
    expect(parseInviteUrl('/join/HXBKUJP7#token=sk_g_x')).toEqual({ joinCode: 'HXBKUJP7', groupToken: 'sk_g_x' })
  })

  it('refuse un /join/ sans code et une URL vide', () => {
    expect(parseInviteUrl('https://x/join/')).toBeNull()
    expect(parseInviteUrl('')).toBeNull()
    expect(parseInviteUrl('garbage://%')).toBeNull()
  })

  it('isInvitePath reconnait /join/CODE (pour nettoyer l’URL apres usage)', () => {
    expect(isInvitePath('/join/HXBKUJP7')).toBe(true)
    expect(isInvitePath('/join/')).toBe(true)
    expect(isInvitePath('/')).toBe(false)
    expect(isInvitePath('/g/abc')).toBe(false)
  })
})
