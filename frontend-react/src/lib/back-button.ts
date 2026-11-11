import { Capacitor } from '@capacitor/core'

/**
 * Bouton BACK sur Android (cible : l'app est publique).
 *
 * Le defaut Capacitor etait note dans PROGRESS.md : BACK quittait l'app, les
 * dialogues ne l'interceptaient pas — un dialogue ouvert + BACK = app fermee.
 * Avec targetSdk 36, `onBackPressed` est deprecie (OnBackInvokedDispatcher) :
 * on reste sur le chemin Capacitor, qui emule BACK pour le web.
 *
 * Strategie en 3 etages, sans declarer chaque dialogue un par un :
 *   1. un overlay Radix est ouvert -> BACK = Escape. Radix (Dialog, AlertDialog,
 *      DropdownMenu, Sheet) ecoute keydown Escape et se ferme lui-meme, y
 *      compris le plus haut d'une pile. C'est le seul branchement qui ne
 *      demandera pas de maintenance a chaque nouveau dialogue.
 *   2. sinon, si l'app a une page precedente -> remonter (history.back,
 *      React Router suit le popstate).
 *   3. sinon -> minimiser, pas fermer : l'utilisateur reprend l'app ou la ferme
 *      lui-meme depuis le switcher.
 */

/** Surfaces Radix montees et ouvertes (le dernier monte = le plus haut). */
const OPEN_SURFACE =
  '[role="dialog"][data-state="open"], [role="alertdialog"][data-state="open"], [role="menu"][data-state="open"], [role="menu"][data-state="checked"], [role="menu"][data-state="unchecked"]'

export function hasOpenOverlay(doc: Document = document): boolean {
  return doc.querySelector(OPEN_SURFACE) !== null
}

export function sendEscape(): void {
  // Radix (DismissableLayer) ecoute sur `document`, pas sur `window` : un
  // evenement lance sur window ne remonte pas jusqu'a document (window est le
  // haut de la chaine), donc le dialogue ne se fermerait pas.
  document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }))
}

export async function handleBackButton(): Promise<'closed-overlay' | 'navigated-back' | 'minimized'> {
  if (hasOpenOverlay()) {
    sendEscape()
    return 'closed-overlay'
  }
  if (window.history.length > 1) {
    window.history.back()
    return 'navigated-back'
  }
  const { App } = await import('@capacitor/app')
  await App.minimizeApp()
  return 'minimized'
}

/** A appeler une seule fois, au demarrage, cote natif : tant qu'un listener
 *  `backButton` existe, Capacitor ne ferme plus l'app de son cote. */
export function registerBackButton(): void {
  if (!Capacitor.isNativePlatform()) return
  void import('@capacitor/app').then(({ App }) => {
    void App.addListener('backButton', () => {
      void handleBackButton()
    })
  })
}
