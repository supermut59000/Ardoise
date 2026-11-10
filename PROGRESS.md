# PROGRESS — App mobile Ardoise + panneau Dons (2026-07)

## Objectif
1. Backend Rust : compteur MAU (option B, table `mau_heartbeat`) + endpoint `GET /api/v1/system/stats` (+ admin dons).
2. Frontend : panneau Dons dans le menu (deux barres : utilisateurs/mois + dons/mois), partagé web & mobile.
3. App Android (Capacitor 8) selon `~/Work/guide-app-android/`, tests émulateurs Android 14 (`vroomvroom`) + 16 (`vroomvroom36`).
4. AAB signé pour le Play Store.

## Fait
- Backend : 28/28 tests cargo verts. E2E curl vérifié : 2 syncs → monthly_users=1 (dedup), admin dons 12.5 OK, 401 sans clé. Binaire release rebuildé.
- Frontend : `getStats()` + `DonationsDialog` (2 barres, dégradation propre si endpoint absent) + item menu « Dons & stats » (Heart) + StatusBarSync + `--sat` via max() dans index.css. tsc propre, vitest 192→196 verts.
- Coque Capacitor : `cap add android` + MainActivity insets (copie playbook) + styles (light #F6F7FA icônes sombres / dark #000000 icônes claires) + icônes/splash générés (@capacitor/assets, source 1024 dans `assets/`) + keystore `~/.keys/ardoise-upload.jks` (SHA-256 F2:18:67:B6:…) + scripts npm `build:mobile:test|prod`.
- **Mixed content** (bug trouvé sur émulateur) : page `https://localhost` (androidScheme) → fetch `http://10.0.2.2` BLOQUÉ par le WebView. Correctif = pattern VroomVroom : `CapacitorHttp` (pont natif, sans CORS ni mixed-content) pour les endpoints JSON uniquement (`request()` + `checkApiKey()` dans sync/client.ts) ; **SSE reste en fetch brut** (le pont buffer les streams — bug Capacitor connu). Manifest : cleartext autorisé UNIQUEMENT pour 10.0.2.2 (network_security_config.xml) + permission VIBRATE (haptics).
- **Design app local-first confirmé** : créer un groupe = local seulement ; c'est le PARTAGE qui l'enregistre sur le serveur (partager → 401 → dialog mot de passe → sync).
- Astuce émulateur : le dropdown Radix se referme sur tap synthétique rapide (pointerup avant montage) ; technique fiable = `input swipe X Y X Y+70 900` (drag lent qui finit DANS le menu) puis taps normaux sur les items (coordonnées via `uiautomator dump`).
- (démarrage) Lecture guide VroomVroom : pipeline Capacitor 8, JDK21 `~/.local/android-tools/jdk21`, SDK `~/.local/android-tools/sdk`, insets edge-to-edge (`--sat`, px→dp), `androidScheme: https`, build `bunx cap sync android && ./gradlew assembleRelease bundleRelease --no-daemon`, vérif aapt2/apksigner.
- Backend : axum + SQLite WAL, auth = `X-API-Key` (instance) + jeton groupe ; tables groups/operations/push_subscriptions/server_meta(id=1, generation).
- Frontend : `API_BASE = VITE_API_URL ?? '/api/v1'` ; menu = dropdown dans `pages/Groups.tsx` ; clés API en localStorage.
- Serveur prod `https://Ardoise.ouiouibaguette.fr` : healthy, API_KEY activé (401 sans clé) → pas de test prod possible ici, test émulateur sur backend LOCAL (dev mode, port 8065, `10.0.2.2` depuis l'émulateur).
- `pi` (192.168.25.7) injoignable depuis cette machine → **déploiement serveur reporté** : il faudra `sh scripts/deploy.sh` sur le serveur quand il est joignable. L'UI Dons doit dégrader proprement si `/system/stats` est absent (HTML SPA fallback / 404).

## Décisions (conservatoires, à valider)
- Package id : `fr.ouiouibaguette.ardoise` (suite logique de `fr.ouiouibaguette.vroomvroom`).
- Keystore Ardoise **séparé** de celui de VroomVroom (nouvelle app) ; généré ce jour, non versionné (`android/key.properties` + `.jks` dans .gitignore).
- Version : `1.0.0` / `versionCode 1`.
- Push : Web Push indisponible dans le WebView Capacitor → notifications off dans l'app (hook `use-push` déjà gère l'état `unsupported`). Bridge `@capacitor/push-notifications` = travail suivant, hors scope v1.
- Dons : montants maintenus à la main côté serveur (admin endpoint `POST /system/stats/donations` derrière le mot de passe instance). Objectifs barres : `users_goal` (défaut 100) et `donations_goal` (défaut 50 €) en colonnes `server_meta`.
- Compteur MAU = `INSERT OR IGNORE` dans `check_group_token` (chaque requête authifiée groupe : sync/pull/push/events).

## Suite (ordre)
1. [x] PROGRESS.md
2. [ ] Backend heartbeat + stats + tests cargo
3. [ ] Frontend panneau Dons + tests vitest + build
4. [ ] Scaffolding Capacitor (config, MainActivity insets, styles, icônes, keystore)
5. [x] Build mobile test (VITE_API_URL=http://10.0.2.2:8065/api/v1) + backend local (API_KEY=localtest, DB /tmp/ardoise-mobile.db)
6. [x] Émulateur Android 14 (1080x2400) : E2E complet — création groupe, partage → 401 → mot de passe localtest → enregistré (QR 98KA62J4), panneau Dons light+dark avec vraies données (2 users / 12,50 €), heartbeat vérifié côté DB. Captures /tmp/ardoise-test/14-*.
7. [x] Émulateur Android 16 (1080x1920) : E2E complet — même parcours, 3e groupe enregistré, panneau Dons light+dark (3 users / 12,50 €), edge-to-edge OK les deux modes. Captures /tmp/ardoise-test/16-*.
8. [ ] Build prod + AAB signé + vérifs aapt2/apksigner (en cours)
9. [ ] Commits (backend, frontend, app) — WIP du user déjà dirty : ne committer QUE mes fichiers
10. [ ] Déploiement serveur (à faire quand `pi` est joignable) + CORS_ORIGINS https://localhost pour le SSE temps réel (sinon fallback polling 20 s, l'app fonctionne quand même)

## Notes de test (astuces) 
- Radix dropdown : tap synthétique rapide = ouverture+fermeture instantanée (pointerup avant montage) ; utiliser un DRAG lent `input swipe X Y X Y+70 900` qui finit DANS le menu, puis taps normaux sur les items (coordonnées via `uiautomator dump`).
- Clavier ouvert = le dialog Radix se décale vers le haut : saisir le texte TANT QUE le champ est focalisé (autoFocus) et taper Valider aux coordonnées du layout clavier, ou fermer le clavier d'abord.
- La touche BACK quitte l'app (les dialogs ne l'interceptent pas) — à noter pour un futur travail (interception back Capacitor).
- `adb` : ne JAMAIS pipé sur `| head` (SIGPIPE tue l'émulateur) ; éviter les jobs adb parallèles sur le même device (taps qui se croisent).

## Règles du guide à respecter
- aapt2 badging + apksigner verify après CHAQUE build.
- `--sat` : px physiques → dp (`/ density`).
- `StatusBarStyle.Dark` = texte CLAIR, `Light` = texte SOMBRE.
- Jamais `git add -A` sur des branches de publication.
- `set -o pipefail` dans les chaînes de build.
