import { useEffect } from 'react'
import { useTheme } from 'next-themes'
import { Capacitor } from '@capacitor/core'
import { StatusBar, StatusBarStyle } from '@capacitor/status-bar'
/**
 * Pilote les icônes de la barre de statut Android selon le thème de l'APP.
 * (Copié du playbook VroomVroom §5.2.)
 *
 * ATTENTION (piège Capacitor) : l'enum désigne la COULEUR DU FOND, pas celle
 * du texte :
 *   - StatusBarStyle.Dark  = « Light text for dark backgrounds » → fond SOMBRE
 *   - StatusBarStyle.Light = « Dark text for light backgrounds » → fond CLAIR
 * Le mapping est donc inversé par rapport à l'intuition.
 */
export function StatusBarSync() {
  const { theme, resolvedTheme } = useTheme()
  // resolvedTheme suit le système en attendant que le stockage soit chargé.
  const effective = theme === 'system' || theme == null ? resolvedTheme : theme
  const dark = effective === 'dark'
  useEffect(() => {
    if (!Capacitor.isNativePlatform()) return
    StatusBar.setStyle({
      style: dark ? StatusBarStyle.Dark : StatusBarStyle.Light,
    }).catch(() => {})
  }, [dark])
  return null
}
