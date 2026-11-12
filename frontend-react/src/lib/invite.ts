export interface InviteCredentials {
  joinCode: string
  groupToken: string
}

/** Préfixe de chemin des liens d'invitation (les App Links Android portent
 *  dessus : `android:pathPrefix="/join"` dans AndroidManifest.xml). */
export const JOIN_PATH = '/join/'

/**
 * Lien d'invitation.
 *
 * - Le CODE est dans le CHEMIN (`/join/HXBKUJP7`) : c'est ce qui permet a
 *   Android d'ouvrir l'app installee (App Links, vérification par
 *   `/.well-known/assetlinks.json`) au lieu du navigateur.
 * - Le JETON DE GROUPE reste dans le FRAGMENT : le fragment n'est jamais envoyé
 *   à Caddy, nginx ni au backend, donc il ne finit ni dans les journaux, ni dans
 *   l'historique partagé.
 * - Le mot de passe de l'instance n'y est JAMAIS : il doit déjà être configuré
 *   sur l'appareil qui rejoint (zéro confiance : un QR = un seul groupe).
 */
export function buildAutomaticInvite(origin: string, joinCode: string, groupToken: string): string {
  const code = joinCode.trim().toUpperCase()
  const url = new URL(`${JOIN_PATH}${encodeURIComponent(code)}`, origin)
  if (groupToken) url.hash = new URLSearchParams({ token: groupToken }).toString()
  return url.toString()
}

/**
 * Reconnaît un lien d'invitation sous ses trois formes :
 *   /join/CODE[...][#token=…]      (nouvelle forme, App Links)
 *   #join=CODE&token=…             (ancienne forme, liens déjà partagés)
 *   ?join=CODE                     (ancienne forme, query)
 * Accepte une URL absolue OU relative, et l'URL de lancement native.
 */
export function parseInviteUrl(href: string): InviteCredentials | null {
  if (!href) return null
  let u: URL
  try {
    u = new URL(href, 'http://localhost')
  } catch {
    return null
  }
  const fromPath = u.pathname.startsWith(JOIN_PATH)
    ? decodeURIComponent(u.pathname.slice(JOIN_PATH.length).split('/')[0] ?? '')
    : ''
  const fragment = new URLSearchParams(u.hash.replace(/^#/, ''))
  const query = new URLSearchParams(u.search)
  const joinCode = (fromPath || fragment.get('join') || query.get('join') || '').trim()
  const groupToken = fragment.get('token') || query.get('token') || ''
  return joinCode ? { joinCode, groupToken } : null
}

/** Vrai si l'URL courante est un lien d'invitation (à réécrire en '/' après usage). */
export function isInvitePath(pathname: string): boolean {
  return pathname === '/join' || pathname.startsWith(JOIN_PATH)
}

/** Ancienne forme (fragment seul), gardée pour les appels existants. */
export function parseAutomaticInvite(hash: string): InviteCredentials | null {
  const bare = hash.replace(/^#/, '')
  return parseInviteUrl(bare ? `http://localhost/#${bare}` : '')
}
