import { useEffect, useRef } from 'react'
import { Capacitor } from '@capacitor/core'
import { parseInviteUrl } from '@/lib/invite'

/**
 * Rejoint automatiquement le groupe porté par le lien d'invitation.
 *
 * Trois origines, dans l'ordre où elles arrivent :
 *  1. le WEB : `https://ardoise…/join/CODE#token=…` — le navigateur (ou le
 *     scanner QR) ouvre l'URL, l'app la lit au montage, puis la réécrit pour que
 *     le code ne reste ni dans la barre d'adresse ni dans l'historique ;
 *  2. le WEB, anciens liens déjà partagés : `#join=CODE&token=…` ou `?join=CODE` ;
 *  3. le NATIF : l'App Link ouvre l'app, et c'est `App.getLaunchUrl()` qui donne
 *     l'URL d'intention — la WebView démarre toujours sur les assets embarqués
 *     (`https://localhost`), donc ce lien ne passe jamais par le DOM.
 *
 * Le mot de passe de l'instance n'est jamais dans le lien : il doit déjà être
 * configuré sur l'appareil qui rejoint (un QR = un seul groupe).
 */
export function useAutomaticInvite(join: (code: string) => void): void {
  const joinRef = useRef(join)
  joinRef.current = join
  const autoJoined = useRef(false)

  useEffect(() => {
    if (typeof window === 'undefined') return

    const consume = (href: string) => {
      const invite = parseInviteUrl(href)
      if (!invite?.joinCode || autoJoined.current) return
      autoJoined.current = true
      // Credentials consommés : on garde le chemin de l'app (jamais /join/…) et on
      // jette query + fragment avant de parler au serveur.
      window.history.replaceState(null, '', window.location.pathname.replace(/^\/join\/.*/, '/') || '/')
      joinRef.current(invite.joinCode)
    }

    const onNavigate = () => consume(window.location.href)
    consume(window.location.href)
    // Navigation vers un lien dans le même onglet (pas de rechargement) : sans
    // ces écouteurs, le lien était avalé et personne ne rejoignait le groupe.
    window.addEventListener('hashchange', onNavigate)
    window.addEventListener('popstate', onNavigate)

    if (Capacitor.isNativePlatform()) {
      void import('@capacitor/app')
        .then(({ App }) => App.getLaunchUrl())
        .then((info) => {
          if (info?.url) consume(info.url)
        })
        .catch(() => {
          /* pas de lien de lancement : saisie du code à la main */
        })
    }

    return () => {
      window.removeEventListener('hashchange', onNavigate)
      window.removeEventListener('popstate', onNavigate)
    }
  }, [])
}
