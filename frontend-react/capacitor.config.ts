import type { CapacitorConfig } from '@capacitor/cli'

// Coque Android Capacitor autour de la meme app web (voir le playbook
// ~/Work/guide-app-android/ — pipeline VroomVroom, §5.2 pour les insets).
//
// L'URL du backend est injectee A L'ETAP DE BUILD via VITE_API_URL :
//   - build test (emulateurs)  : http://10.0.2.2:8065/api/v1  (localhost de la box)
//   - build production (AAB)   : https://Ardoise.ouiouibaguette.fr/api/v1
// Sans VITE_API_URL, l'app web reste en same-origin /api/v1 (serveur web).
const config: CapacitorConfig = {
  appId: 'fr.ouiouibaguette.ardoise',
  appName: 'Ardoise',
  webDir: 'dist',
  server: {
    // https scheme in the WebView: required for the PWA service worker and
    // web APIs to behave like a browser (playbook §5.1).
    androidScheme: 'https',
  },
}

export default config
