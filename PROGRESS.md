# PROGRESS — App mobile Ardoise + panneau Dons (2026-07)

> **2026-11-11 — audit mise en prod stores** : voir `context/09_store-launch.md`
> (Play Store + App Store iOS + durcissement secu/bugs). Fait : 33/33 cargo, 200/200 vitest,
> `bundleRelease` OK, `bundletool validate` AAB = 0 warning/0 erreur, AAB aligné sur le code
> courant (hash `index-D5AlneTw.js`). Blocages : prod backend plus vieux que `a19646a`
> (pas de `capacity_tiers` dans `/system/stats`), aucune politique de confidentialité, aucun
> rate limiting, `allowBackup=true` sans `dataExtractionRules`, rien de côté iOS.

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

## Fait — durcissement pré‑store (2026‑11‑11, 4 commits, avant toute upload Play)

Décisions prises ce jour : iOS **reporté** (ni Mac ni runner CI) ; bouton de don **conservé**
dans les builds stores (risque Play §4 / Apple 3.1.1 assumé) ; **durcir avant d'uploader** ;
le serveur a été mis à jour par l'utilisateur (`capacity_tiers` présent dans `/system/stats`,`users_capacity=80000`, APP_KEY refusé sur l'admin → 403).

1. **`7ef36a0` — budgets par client** (`rust/src/rate.rs`) : token buckets par (scope, client)
   pour les 4 quotas qui étaient déclarés et **jamais lus**. Identité = **dernière** entrée de
   `X-Forwarded-For` (celle que Caddy ajoute) → les entrées qu'un attaquant invente ne l'exonèrent
   pas (test dédié). Plafond de 5000 buckets + repli sur un budget partagé (des XFF aléatoires ne
   font plus grossir la mémoire). 429 + `Retry-After`. Côté client : `RateLimitedError` + cooldown
   module-wide honore `Retry-After` (clampé à 2 min), donc une salve 429 ne tourne pas en boucle.
   + `ct_eq` à la place de `token != g.group_token`.
2. **`1658e58` — plafonds de charge** : `MAX_OPS_PER_REQUEST` (5000, 413), `MAX_OPS_PER_GROUP`
   réellement appliqué (`db::count_ops`, compte lazy), `MAX_SSE_PER_KEY` = streams SSE simultanés
   par client (ticket dans l'état du stream → rendu à la fermeture de la connexion).
   Piège trouvé : un `MutexGuard` std tenu par-dessus un `.await` (temporaire du scrutinee de
   `match`) rend la future non-Send → axum rejette l'handler avec un E0277 muet.
3. **`af7cfdf` — backup Android** : `allowBackup="false"` + `xml/data_extraction_rules.xml`
   (cloud-backup ET device-transfer vides). Les `sk_g_…` et la clé d'instance ne partent plus dans
   le cloud Google ni sur un nouvel appareil. Vérifié **dans l'APK** (aapt2 xmltree + resources),
   pas seulement dans la source. Compensation : l'export (rendu fonctionnel en natif, point 4).
4. **`7c1db17` — pages légale + purge** : `frontend-react/public/privacy.html` (le domaine ne
   servait que le fallback SPA avant), item de menu « Confidentialité & données » →
   `lib/external.privacyUrl()` (dans la WebView l'app vit sur `https://localhost` : l'URL est
   déduite de l'origine de l'API, jamais relative), `ardoise purge [--inactive-days N] [--apply]`
   (dry-run par défaut) + `deploy/ardoise-purge.{service,timer}`. Les tombstones d'un groupe
   VIVANT ne sont jamais purgées (fold : DELETE IS TERMINAL).
   ⚠️ **Deux champs à confirmer dans privacy.html** (marqués en commentaire HTML) : l'adresse de
   contact et la dénomination de l'éditeur.
5. **`43aec13` — bugs mobile corrigés** : BACK ferme l'overlay ouvert (Escape sur `document`,
   Radix se ferme seul) → history.back → `App.minimizeApp()` ; export JSON/CSV qui ne faisait
   **rien** en WebView (`Blob` + `<a download>`) → `Filesystem.writeFile` (Documents, repli Data
   sans permission) + `Share.share` via le FileProvider. Permissions de l'APK inchangées
   (INTERNET + VIBRATE seulement) malgré les 3 plugins ajoutés.
6. **Chain de release** : `scripts/release-mobile.sh` (verrou arbre propre → tests → versionCode/
   versionName dans build.gradle → bundleRelease → `bundletool validate` → aapt2 badging →
   apksigner (refuse la clé debug) → artefacts nommés + `dist/Ardoise-vX.release.json` avec le
   commit exact → `android/version_code`), `scripts/verify.sh` (gate local),
   `.forgejo/workflows/ci.yml` (demande un runner Forgejo) .

Compteurs : **cargo 58/58** (33 → 58), **vitest 223/223** (200 → 223), tsc propre, build release
0 warning, `bundletool validate` exit 0 sur l'AAB avec plugins.

## Artefact prêt (Play) — 2026‑11‑11

- `dist/Ardoise-v1.0.0-1.aab` (upload Play) + `.apk` (sideload), sha256 et commit consignés dans
  `dist/Ardoise-v1.0.0.release.json`.
- Vérifications passées sur **l'artefat** : `bundletool validate` sans alerte, `aapt2` applicationId
  / versionCode 1 / versionName 1.0.0 / **targetSdk 36**, `allowBackup=false` +
  `dataExtractionRules` présents, signature `CN=Ardoise` SHA‑256 `f21867b6…` (cle release, pas debug).
- ⚠️ Ce build a été fait avec `--allow-dirty` (ton WIP invite/use-sync/engine dans l'arbre) : **le
  vrai upload sort d'un run sans ce flag**, donc d'un arbre commité, sinon le `release.json`
  promet un commit qui ne contient pas ce qui est réellement dans l'AAB.
- `scripts/verify.sh` : **tout vert** (58/58 cargo, 223/223 vitest, tsc, build web, 2 AAB valides).

## Suite (ordre) — chantier 14 et reste de la mise en prod

1. [ ] Confirmer contact + éditeur dans `privacy.html`, déployer (redeploy serveur : la prod ne
     sert pas encore `privacy.html` ni les nouveaux quotas Rust).
2. [ ] Sur le serveur : `git pull` + `scripts/deploy.sh`, puis `sudo cp deploy/ardoise-purge.*`
     + dry-run (`systemctl start ardoise-purge.service`) avant de passer à `--apply`.
     Ajouter le throttle Caddy en defense-in-depth (le Rust compte la dernière entrée XFF).
3. [ ] Régler le keystore : `chmod 600 ~/.keys/ardoise-upload.jks frontend-react/android/key.properties`
     + backup hors ligne (le `.jks` est en 644, lisible par n'importe quel process).
4. [ ] Runner Forgejo (ou GitHub Actions) pour que `.forgejo/workflows/ci.yml` tourne vraiment.
5. [ ] Fiche Play : Data safety, classification, captures (téléphone **et** tablette), icône 512,
     graphic vedette, Play App Signing, e-mail support. Voir `context/09_store-launch.md` §3.
6. [ ] Test de l'app contre la **vraie** prod (jamais fait : les tests visaient `10.0.2.2`),
     critères : panneau Dons affiche « capacité 80 000 », BACK ferme les dialogues, export
     partageable depuis le Share sheet, 429 géré proprement.
7. [ ] Chiffres à surveiller après exposition publique : `MAX_RESOLVES_PER_MIN` (30),
     `MAX_WRITES_PER_MIN` (60), `MAX_GROUPS_PER_KEY` (100/h), `MAX_OPS_PER_GROUP` (500 000),
     `MAX_SSE_PER_KEY` (20) — réglables par env dans l'unité systemd sans redéploiement de code.

### Historique — checklist v1 (figée 2026‑11‑11)

1. [x] PROGRESS.md
2. [x] Backend heartbeat + stats + tests cargo
3. [x] Frontend panneau Dons + tests vitest + build
4. [x] Scaffolding Capacitor (config, MainActivity insets, styles, icônes, keystore)
5. [x] Build mobile test (VITE_API_URL=http://10.0.2.2:8065/api/v1) + backend local (API_KEY=localtest, DB /tmp/ardoise-mobile.db)
6. [x] Émulateur Android 14 (1080x2400) : E2E complet — création groupe, partage → 401 → mot de passe localtest → enregistré (QR 98KA62J4), panneau Dons light+dark avec vraies données (2 users / 12,50 €), heartbeat vérifié côté DB. Captures /tmp/ardoise-test/14-*.
7. [x] Émulateur Android 16 (1080x1920) : E2E complet — même parcours, 3e groupe enregistré, panneau Dons light+dark (3 users / 12,50 €), edge-to-edge OK les deux modes. Captures /tmp/ardoise-test/16-*.
8. [x] Build prod + AAB signé : `dist/Ardoise-v1.0.0.aab` (Play Store) + `dist/Ardoise-v1.0.0.apk` (sideload). Vérifs : aapt2 badging (fr.ouiouibaguette.ardoise, versionCode 1, 1.0.0, targetSdk 36), apksigner APK = SHA-256 F2:18:67:B6… (keystore Ardoise), URL prod `https://Ardoise.ouiouibaguette.fr/api/v1` confirmée dans le bundle AAB. (apksigner ne vérifie pas le format .aab lui-même — même signingConfig que l'APK.)
9. [x] Commits : 5ccebf1 (rust), eea24ab (frontend), 9f46e2f (android + PROGRESS.md). WIP du user non touché.
10. [x] Déploiement serveur — **fait le 2026‑11‑11** : `/system/stats` renvoie `capacity_tiers`,
     `next_tier_at`, `users_capacity=80000` ; APP_KEY acceptée, refusée sur l'admin (403).
     (`CORS_ORIGINS` doit contenir `https://localhost` pour le SSE dans l'app, sinon polling 20 s.)
11. [x] Lien de don choisi : `DONATION_URL = https://paypal.me/wiwibaguette` (bouton dans le
     panneau Dons ; décision 2026‑11‑11 : conservé dans les builds stores, risque assumé).
12. [ ] Suivi des dons : `curl -X POST .../api/v1/system/stats/donations -H "X-API-Key: <mdp>" -d '{"amount": 12.5}'` (par mois).
13. [ ] Futurs (hors scope v1) : bridge push natif (`@capacitor/push-notifications` + APNs côté
     Rust). FAITS depuis : interception BACK des dialogues (`lib/back-button.ts`), objectifs de
     barres server-side (`capacity_tiers`).

## Warnings Rust (pushmod) — nettoyés
- Les 8 warnings venaient de `generic-array 0.14.9`, qui marque tout son crate `deprecated(note = "please upgrade to generic-array 1.x")` : chaque chemin vers `GenericArray` (import, `clone_from_slice`, `from_slice`, `as_slice`) déclenche le lint.
- Choix : garder p256 0.13 / aes-gcm 0.10 (monter la pile crypto pour un lint ferait bouger le codage push RFC 8291/8188, déjà validé contre FCM) et écrire les mêmes opérations avec les formes non dépréciées :
  - `SecretKey::from_bytes(&GenericArray::clone_from_slice(..))` → `SecretKey::from_slice(..)` (`random_p256`, `vapid_secret`)
  - `Aes128Gcm::new(Key::<_>::from_slice(&cek))` → `Aes128Gcm::new_from_slice(&cek)` (`KeyInit` de crypto-common)
  - `cipher.encrypt(Nonce::from_slice(&nonce), ..)` → `let nonce_arr = nonce.into();` (`impl From<[T; N]>` de generic-array, type inféré par `encrypt`)
  - `sig.to_bytes().as_slice()` → `&sig.to_bytes()[..]`
  - imports `GenericArray`, `Key`, `Nonce` supprimés du haut du fichier
- Garde-fou ajouté : `crypto_api_swap_is_byte_identical` dans `pushmod.rs` — ancien et nouvel appel dans le même test, `#[allow(deprecated)]` sur la forme ancienne : clé publique P-256 identique, signature ES256 base64url identique, chiffré AES-128-GCM identique octet pour octet, longueur = clair + 16 (tag). Le module push n'a aucun autre test de chiffrement : sans ce test, une montée de crate aurait cassé FCM en silence.
- Noms non snake_case dans les tests de `main.rs` (`bodyA/tokenA/bodyB/tokenB`) renommés en `body_a/token_a/...` : les 6 derniers warnings du build de test disparaissent. Build de prod et build de test : 0 warning, 30/30 tests.

## Capacité en paliers (remplace le modèle linéaire)
- Decision utilisateur : base 80 000 sans aucun don, puis table de paliers manuelle, réglable sans redéploiement ; affichage = le nombre seul + barre des dons vers le prochain palier.
- **DB** : table `capacity_tiers (at_eur REAL PRIMARY KEY, users INTEGER NOT NULL)`, seed `(0 → 80000), (12 → 120000)` si table vide. Colonnes `capacity_users` / `capacity_donations` (ancien modèle linéaire) gardees dans le schema mais non lues.
- **Rust** : `db::capacity_tiers()`, `db::replace_capacity_tiers()` (BEGIN/DELETE/INSERT/COMMIT en batch, ROLLBACK si echec — `with_writer` ne donne qu une `&Connection`, donc pas de `conn.transaction()`), `main::tier_capacity(tiers, donations)` = palier le plus haut dont `at <= donations` (None = palier max atteint), helper `is_owner()` partagé par les deux routes admin.
- **Routes** : `GET /api/v1/system/stats` renvoie desormais `users_capacity`, `capacity_tiers[{at,users}]`, `next_tier_at`, `next_tier_users` (+ `donations_goal` conservé pour les clients anciens). `POST /api/v1/system/stats/capacity-tiers` (cle OWNER seulement, 403 avec la cle app) remplace toute la table ; validations : liste non vide, <= 32 paliers, at >= 0 fini, users >= 0, montants uniques ; tri cote serveur.
- **Front** : `AppStats` + `capacity_tiers?/next_tier_at?/next_tier_users?`, helper `donationsGoal(stats)` → `{goal, label}` ; carte utilisateurs = « capacite 120 000 » (sans mention des dons), carte dons = barre vers `next_tier_at` avec « prochain palier : 30,00 € (200 000 utilisateurs) » ou « palier maximum atteint » ; repli « objectif X » si le serveur n a pas la table (ancien build).
- Régler la table en prod :
  `curl -X POST -H "X-API-Key: <OWNER>" -H 'Content-Type: application/json' -d '{"tiers":[{"at":0,"users":80000},{"at":12,"users":120000},{"at":30,"users":200000}]}' https://Ardoise.ouiouibaguette.fr/api/v1/system/stats/capacity-tiers`

## Double clé + capacité (2e itération)
- **Rust** : `APP_KEY` (env, clé publique embarquée dans l'app) en plus de `API_KEY` (owner/admin). Le middleware accepte les deux ; l'endpoint admin `POST /system/stats/donations` EXIGE la clé owner (403 avec la clé app). Groupes : protection par jeton groupe inchangée (la clé instance/app est juste la porte d'entrée). Test dédié `app_key_grants_app_access_but_never_admin` (29/29 cargo).
- **Capacité** : `users_capacity = dons × capacity_users / capacity_donations` (défauts 80000 / 12 €), colonnes `server_meta` ajustables. Panneau : « Utilisateurs du mois » / « capacité 83 333 (financée par les dons) » ; à 0 € : « capacité 0 — les dons financent la capacité ».
- **Front** : `VITE_APP_KEY` embarquée au build (scripts npm). Priorité : clé saisie par l'utilisateur > clé embarquée. E2E vérifié SANS mot de passe : install → groupe → partage → QR immédiat (groups:1, heartbeat:1 côté serveur), panneau Dons OK.
- **Clé prod APP_KEY** (dans le AAB + à mettre dans l'env du serveur) : `XoVljrpXFF007MwJd7JVQIa4DT-7un0UjIq1ssBPn-U` (semi-publique par design : dans l'APK, permissions limitées — pas d'admin).
- AAB/APK rebuildés avec tout : `dist/Ardoise-v1.0.0.{aab,apk}` (v1.0.0, signature F2:18:67:B6…, clé prod confirmée dans le bundle).
- Commit : 28f6fdb.

## État final
- Backend : 29/29 tests cargo. Frontend : 194/194 vitest, tsc + oxlint propres.
- App : E2E vérifiée Android 14 + 16, AVEC et SANS mot de passe (clé embarquée), panneau Dons light+dark avec capacité. Captures : /tmp/ardoise-test/.
- **Déploiement serveur (à faire sur la box quand elle est joignable)** :
  1. `git pull` (les 4 commits : 5ccebf1, eea24ab, 9f46e2f, 28f6fdb)
  2. Dans l'unité systemd ardoise (ou .env) ajouter : `APP_KEY=XoVljrpXFF007MwJd7JVQIa4DT-7un0UjIq1ssBPn-U` et `CORS_ORIGINS=http://localhost:3060,http://localhost:8065,https://localhost` (Rust lit CORS_ORIGINS, pas BACKEND_CORS_ORIGINS)
  3. `sh scripts/deploy.sh` (rebuild frontend + binaire + restart)
  4. Vérif : `curl -H "X-API-Key: $APP_KEY" https://Ardoise.ouiouibaguette.fr/api/v1/system/stats` → JSON (pas le HTML de la SPA)
  5. AAB : `dist/Ardoise-v1.0.0.aab` → Play Console (test interne → production) ; APK sideload : `dist/Ardoise-v1.0.0.apk`.
  6. Chaque mois : `curl -X POST .../api/v1/system/stats/donations -H "X-API-Key: <API_KEY owner>" -d '{"amount": <total>}'`
- **Quotas : vérifié, il n'y en a AUCUN en Rust.** `MAX_GROUPS_PER_KEY` / `MAX_OPS_PER_GROUP` / `MAX_WRITES_PER_MIN` / `MAX_SSE_PER_KEY` sont lus depuis l'env dans `Config` mais **jamais utilisés** (0 call site, grep `cfg.max_` = 0) : c'est du vestige du design FastAPI, ni web ni mobile ne sont limités. Ma mise en garde précédente (SSE partagé à 20) était fausse — la clé app partagée n'a donc aucun effet quota. Seule limite réelle du backend : `MAX_STREAM_GROUPS = 50` (nb de groupes qu UNE connexion SSE peut ecouter) et le canal broadcast de 64 messages par groupe (un client tres lent est desynchronise, pas bloque).
- Bouton don : `DONATION_URL = https://paypal.me/wiwibaguette`, style `bg-paypal` (tokens `--paypal` / `--paypal-deep` / `--paypal-foreground` dans index.css, meme valeur light+dark : couleur de marque tiers, pas une couleur d'app). Ouverture via `@capacitor/browser` (Chrome Custom Tab) en natif, `window.open` sur le web — `window.open` seul est avale par la WebView.
- ⚠️ **Politique Play (a savoir avant la mise en production)** : la Payments policy de Google interdit qu une app « conduise l utilisateur vers un moyen de paiement autre que le billing Google Play » (section 4), et le billing Google Play ne doit PAS etre utilise pour des dons (section 3B). Les dons passent par une exception pour organismes a but non lucratif verifies. En pratique beaucoup d apps libres ont un lien de don (Patreon/Liberapay/Ko-fi) sans souci, mais le risque de refus existent. Options si Google tique : (1) garder le bouton seulement dans l APK sideload / F-Droid et mettre le lien PayPal dans la fiche Play (champ site web / description), (2) gate du bouton par flag de build (`VITE_DONATION_URL=` vide pour le bundle Play). L APK currently a le bouton actif.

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

## 2026-11-12 (apres-midi) — App Links + AAB de store

- Decision utilisateur : committer son WIP (invite/engine/use-sync, commits `5dbe2ff`
  `0e43a4c`) puis builder ; implementer les **App Links** maintenant.
- QR desormais `https://ardoise.ouiouibaguette.fr/join/<CODE>[#token=…]` : le code dans le
  chemin (filtre Android), le jeton dans le fragment (jamais dans les journaux). Le binaire sert
  `/.well-known/assetlinks.json` depuis `ASSET_LINK_FINGERPRINTS` (404 si non configure).
- Verifie sur l'emulateur (donnees effacees) : `am start -a VIEW -d …/join/HXBKUJP7` → l'app
  s'ouvre, rejoint le groupe, les 6 depenses arrivent de la prod. Sans l'empreinte sur le
  serveur, Android laisse le lien au **navigateur** (verifie : Chrome a ouvert l'app web).
- **AAB du Store** : `dist/Ardoise-v1.0.0-1.aab` (sha256 `caa097c3…`, commit `0e43a4c`,
  versionCode 1, targetSdk 36, signature release `f21867b6…`) via `scripts/release-mobile.sh`.
- Captures Store : `/tmp/ardoise-store-shots/` — 10 fichiers numerotes (clair + sombre).
- Reste : (1) redemarrer le service avec `ASSET_LINK_FINGERPRINTS` (l'empreinte de l'upload key
  est dans `deploy/ardoise.service`) puis `pm verify-app-links --re-verify` ; (2) ajouter
  l'empreinte de la cle d'application Play App Signing a la liste ; (3) captures TABLETTES
  (AVD 10" a creer) si Play les reclame ; (4) track interne 14 j si compte personnel recent.

## 2026-12-11 — rapport de tests client (ardoisetest) : correctifs auth + polish

- Fait : bugs SSE corrigés (`openSse` utilisait `getApiKey` au lieu de `apiKeyToSend` →
  aucune clé sur les streams natifs ; un 401 sur un stream = tempête de reconnexion →
  le stream s'arrête et se rouvre après auth, test de régression dans `use-sync.test.tsx`) ;
  contexte du mot de passe (hint sur la page d'accueil, 404 vs réseau distingués au join,
  dead-end `/g/<id>` expliqué) ; accents français sur ~50 chaînes UI + 2 tests ; toast de
  confirmation d'export ; wording des états vides. Vérifiés non-bogues : stack d'avatars
  (preuve pixel sur la capture du testeur), 403→register = self-heal par design.
  Gate : vitest 228/228, `tsc -b`, `vite build` verts. Rapport : `/tmp/ardoisedev/REPORT.md`.
- Suite : déployer en prod (runbook context/10) + rebuild mobile pour que le testeur
  re-teste ; le watcher `scripts/watch-tester-folder.sh` (bg1) réveille la session quand
  `/tmp/ardoisetest` change.
