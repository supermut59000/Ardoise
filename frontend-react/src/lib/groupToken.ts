/** Per-group access token store.
 *
 * Each group gets its own scoped token (sk_g_<32bytes>) returned by the
 * server on registration/resolve. These tokens grant access to exactly one
 * group — if one leaks, only that group is affected, not the entire server.
 *
 * Tokens are stored in localStorage under a JSON key, mapped by groupId.
 */

const STORAGE_KEY = 'ardoise_group_tokens'

export function getGroupToken(groupId: string): string | null {
  try {
    const all = JSON.parse(localStorage.getItem(STORAGE_KEY) || '{}') as Record<string, string>
    return all[groupId] || null
  } catch {
    return null
  }
}

export function setGroupToken(groupId: string, token: string): void {
  try {
    const all = JSON.parse(localStorage.getItem(STORAGE_KEY) || '{}') as Record<string, string>
    all[groupId] = token
    localStorage.setItem(STORAGE_KEY, JSON.stringify(all))
  } catch {
    /* quota exceeded or storage unavailable — harmless fallback */
  }
}

export function clearGroupToken(groupId: string): void {
  try {
    const all = JSON.parse(localStorage.getItem(STORAGE_KEY) || '{}') as Record<string, string>
    delete all[groupId]
    localStorage.setItem(STORAGE_KEY, JSON.stringify(all))
  } catch {}
}

export function clearAllGroupTokens(): void {
  try {
    localStorage.removeItem(STORAGE_KEY)
  } catch {}
}
