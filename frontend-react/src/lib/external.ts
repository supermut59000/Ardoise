import { Capacitor } from '@capacitor/core'
import { API_BASE } from '@/sync/client'

/**
 * Ouvrir une page web hors de l'app (un seul endroit pour ça).
 * Native (Android) : Chrome Custom Tab via @capacitor/browser — un vrai onglet,
 * donc le login du site tiers marche et l'app garde sa propre session.
 * Web : onglet classique. `window.open` seul est avale par la WebView.
 */
export async function openExternalUrl(
  url: string,
  presentationStyle: 'popover' | 'fullscreen' = 'popover',
): Promise<void> {
  if (!url) return
  if (Capacitor.isNativePlatform()) {
    const { Browser } = await import('@capacitor/browser')
    await Browser.open({ url, presentationStyle })
    return
  }
  window.open(url, '_blank', 'noopener')
}

/**
 * URL de la page de confidentialite.
 *
 * Dans la WebView, l'origine de l'app est `https://localhost` : un lien relatif
 * y pointerait dans le vide. La bonne URL est donc l'origine d'ou vient l'API
 * (VITE_API_URL au build), et seulement `/privacy.html` quand l'app web tourne
 * en same-origin. `VITE_PRIVACY_URL` permet a un deploiement de forcer l'URL.
 *
 * Exigence Apple 5.1.1(i) : la politique doit etre accessible DANS l'app, pas
 * seulement dans les champs App Store Connect.
 */
export function privacyUrl(apiBase: string = API_BASE): string {
  const configured = import.meta.env.VITE_PRIVACY_URL
  if (typeof configured === 'string' && configured) return configured
  if (!/^https?:\/\//i.test(apiBase)) return '/privacy.html'
  try {
    return `${new URL(apiBase).origin}/privacy.html`
  } catch {
    return '/privacy.html'
  }
}
