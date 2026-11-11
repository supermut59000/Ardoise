# 09 — Mise en prod stores (Google Play + App Store) — audit 2026-11-11

Audit machine-vérifié sur l'état courant. Les politiques citées sont les politiques
en vigueur en novembre 2026 (sources notées).

---

## 1. État vérifié (ce qui est bon)

| Point | Vérif | Résultat |
|---|---|---|
| Tests backend | `cargo test --release` | **33/33 verts**, 0 warning |
| Tests frontend | `vitest run` | **200/200 verts** (19 fichiers) |
| Typecheck + lint | `tsc -b` + `oxlint` | OK (warnings `only-export-components` seulement) |
| Build mobile prod | `tsc && vite build && cap sync android && ./gradlew bundleRelease` | **BUILD SUCCESSFUL** (45 s) |
| AAB valide | `bundletool validate --bundle=dist/Ardoise-v1.0.0.aab` | exit 0, **0 warning, 0 erreur**, 488 entrées |
| Signature AAB | `META-INF/ARDOISE.SF` + `ARDOISE.RSA` (JAR), cert `CN=Ardoise, O=OuiOuiBaguette, C=FR` | signés upload ✓ |
| Fraîcheur de l'artefact | hash du bundle reconstruit aujourd'hui = `index-D5AlneTw.js` = celui dans l'AAB | **l'AAB correspond au code courant** |
| Contenu prod de l'AAB | grep dans `base/assets/public/assets/index-D5AlneTw.js` | URL `https://Ardoise.ouiouibaguette.fr/api/v1` ✓, `VITE_APP_KEY` ✓, `capacity_tiers` ✓, `paypal.me` ✓ |
| Identité build | `aapt2 dump badging` | `fr.ouiouibaguette.ardoise`, versionCode 1, versionName 1.0.0, **minSdk 24 / targetSdk 36** |
| Target API Play | exigé **API 36 (Android 16) depuis le 31 août 2026** | ✓ conforme (playtargetapi/appsubmit + developer.android.com) |
| Cleartext | `network_security_config.xml` | HTTP autorisé **que** pour `10.0.2.2` (émulateur) ✓ |
| Permissions | `INTERNET`, `VIBRATE` (+ DYNAMIC_RECEIVER interne) | rien d'injustifié → Data Safety simple ✓ |
| TLS prod | Let's Encrypt, TLS 1.3 | ✓ |
| En-têtes prod | HSTS (preload), `x-content-type-options`, `x-frame-options`, `referrer-policy`, `permissions-policy` | ✓ bons |
| Auth prod | `GET /api/v1/system/stats` sans clé → **401** ; avec APP_KEY → **200** | ✓ APP_KEY bien en place sur le serveur |
| ErrorBoundary | `components/layout/ErrorBoundary.tsx` + test | ✓ (pas d'écran blanc sur erreur React) |
| Parsing localStorage | `auth.ts`, `groupToken.ts`, `me.ts` : tous enveloppés try/catch | ✓ pas de crash au démarrage |
| Rust panics | `unwrap/expect` hors tests : lock mutex (46, 54) + tooling debug (777-794) + **démarrage only** (806/822/832/840) | ✓ fail-fast au boot, aucun dans les handlers |

## 2. Ce qui n'est PAS en prod (blocage n°1 : le serveur est en retard)

- `GET /system/stats` en prod renvoie `{donations_goal, monthly_users, users_capacity}` **sans**
  `capacity_tiers` / `next_tier_at` → **le binaire Rust déployé est antérieur à `a19646a`**.
  L'app livrée (AAB du 10/11) attend la nouvelle réponse et retombe sur l'affichage legacy
  « objectif X ». Donc : **AAB actuel + prod actuelle = désynchronisés**.
- `monthly_users = 0`, `monthly_donations = 0` : aucun heartbeat enregistré en prod (l'app n'a
  jamais servi la prod réelle).
- Git : `origin/main` == HEAD (`a19646a`), les commits sont **poussés** ; c'est le serveur qui
  n'a pas été mis à jour (`git fetch origin → 0 commit d'avance`).
- À faire sur le serveur : `git pull` → `sh scripts/deploy.sh` → revérifier `curl -H "X-API-Key: $APP_KEY" .../system/stats` renvoie du
  JSON **avec** `capacity_tiers`, puis régler la table des paliers (curl documenté dans PROGRESS.md).

## 3. Play Store : la checklist obligatoire (état 2026-11)

Prérequis compte (à confirmer dans Play Console → Paramètres → Compte de développeur) :
- Frais déjà payés ✓ (déclaré par le user).
- **Vérification d'identité** : pour un compte déjà vérifié, aucune nouvelle action ; à confirmer
  dans Console. Compte organisation → D-U-N-S requis.
- **Comptes personnels créés après le 13 nov 2023** : closed test obligatoire
  **≥ 12 testeurs optés en continu ≥ 14 jours**, puis « Apply for production » (formulaire
  *About your closed test / app / production readiness*), Production verrouillé tant que non atteint.
  → Si le compte VroomVroom est antérieur, non applicable ; sinon c'est 14 jours de chemin critique
  à démarrer **maintenant**, pas à la fin.

À faire dans Console (aucun n'est fait — le projet n'a aucune trace de listing) :
1. **Politique de confidentialité : BLOQUANT, elle n'existe pas.**
   Aucun fichier ni page : `https://Ardoise.ouiouibaguette.fr/privacy` tombe sur le fallback SPA
   (HTML de l'app, pas une page). Play l'exige pour toute l'app, Apple l'exige **aussi dans l'app**
   (guideline 5.1.1(i)). → créer une vraie page (stats collectées : groupes, dépenses, heartbeat
   mensuel ; hébergement ; suppression ; contact ; aucun tracker, aucune pub).
2. **Data safety section** (obligatoire, formulaire Console) : déclaration collecte/partage/
   suppression + chiffrement en transit. Doit être **cohérente avec la politique de confidentialité**.
3. **Questionnaire de classification de contenu** (IARC) + **publics ciblés** (déclarer 18+, pas
   d'enfants → pas de Family Policy) + déclaration pubs (aucune).
4. **Fiche Play** : icône 512×512, graphic vedette 1024×500, description longue (≤ 5000) + courte
   (80), **≥ 2 captures par type d'appareil pris en charge**. L'app n'a aucun filtre de taille
   d'écran → tablette prise en charge → **captures tablette aussi à fournir** (ou restreindre).
   Site web + e-mail support (publics) obligatoires.
5. **Play App Signing** : activation à la première création d'app. Le keystore
   `~/.keys/ardoise-upload.jks` devient une **clé d'upload uniquement** (la clé de signature applicatif
   est détenue par Google). Conséquences : la fingerprint affichée dans Console ≠ F2:18:67:B6… ;
   il faut prévoir la récupération (compte de secours / contacts).
6. **Versioning** : `versionCode 1` en dur dans `android/app/build.gradle` ; Play refuse tout
   upload avec un versionCode déjà utilisé. Mettre une règle : bump `versionCode` + `versionName`
   par release + **tag git** (`v1.0.0`) + notes de version Console. Aujourd'hui **0 tag git** et
   `dist/` est gitignoré → aucun lien traçable entre l'AAB uploadé et un commit.
7. **Dons (Payments policy)** : le billing Play ne doit **pas** être utilisé pour des dons ; la
   section 4 interdit de conduire l'utilisateur vers un paiement hors Play, avec exception pour
   organismes à but non lucratif vérifiés. Précédent réel : AnkiDroid sanctionné pour un lien
   Open Collective. → **décision** (voir §5) : bouton masqué dans le bundle Play
   (`VITE_DONATION_URL=` vide) + lien sur la fiche Play / le site, bouton gardé pour l'APK
   sideload/F-Droid.
8. **Upload** : `app-release.aab` → track (interne → fermé → production), pas d'APK pour Play
   (AAB obligatoire pour les apps nouvelles depuis août 2021). L'APK `dist/*.apk` reste pour le
   sideload.

Bonus qualité (regardé par Play, et regardable par les users) :
- **BACK qui quitte l'app sans fermer les dialogues** (noté dans PROGRESS) : avec targetSdk 36,
  `onBackPressed` est déprécié (OnBackInvokedDispatcher) → c'est un défaut UX visible, à corriger
  avant une mise en production publique.
- **Export JSON/CSV** : `lib/export.ts` utilise `Blob` + `<a download>` (l. 187-222). Dans la
  WebView Capacitor (et encore plus dans WKWebView iOS), le téléchargement blob n'est pas géré :
  **à tester sur l'émulateur ; si muet, il faut `@capacitor/filesystem`** (ou partager via
  `@capacitor/share`). Un bouton qui ne fait rien dans un store = avis 1 étoile / rejet Apple 2.1.
- **Notifications push absentes dans l'app** (Web Push indisponible en WebView, hook `use-push`
  en `unsupported`) : pour les deux stores c'est le principal écart « app vs site web ».

## 4. App Store iOS : tout est à faire

Contraintes dures (vérifiées) :
- **Capacitor 8 exige Xcode 26+**, iOS Deployment Target **15.0**, Node 22+.
- **Apple : depuis le 28 avril 2026**, toute upload App Store Connect doit être **buildée avec
  Xcode 26 / SDK iOS 26** ; depuis le **9 septembre 2026** les apps doivent cibler **iOS 13+**.
- **Il faut un Mac** : `npx cap add ios` (CocoaPods + Xcode) et l'archivage `xcodebuild` ne
  tournent pas sous Linux. Trois options :
  1. Mac physique (Mac mini ~ le moins cher sur la durée) ;
  2. **GitHub Actions `runs-on: macos-*`** (le repo est privé → minutes payantes) : checkout →
     `npm ci && npm run build && npx cap sync ios` → import du cert `.p12` + provisioning profile
     dans un keychain temporaire → `xcodebuild archive` → upload via **App Store Connect API key** ;
  3. Mac loué (MacStadium / RentAnMac).
  Recommandation : CI macOS + `fastlane match` pour les certificats (le guide OtaKit 2026 décrit
  exactement ce workflow pour Capacitor), sinon gestion manuelle des keychains très fragile.
- **Apple Developer Program : 99 USD/an** (individuel : compte + 2FA ; organisation : D-U-N-S
  obligatoire). Rien de payé côté Apple à ce jour.

Étapes dans l'ordre :
1. Payer l'Apple Developer Program ; activer 2FA ; créer l'App Store Connect API key (Admin) pour CI.
2. Identifiant de bundle `fr.ouiouibaguette.ardoise` (App ID) dans App Store Connect.
3. Sur un Mac/CI : `npx cap add ios` → vérifier deployment target 15.0, build avec Xcode 26.
4. **Choisir iPhone-seul ou universel** : le template Capacitor est universel
   (`TARGETED_DEVICE_FAMILY = "1,2"`), et App Store Connect **rejette une app universelle sans jeu
   de captures iPad**. Décision : soit captures iPad (13" 2064×2752 + 2752x2064), soit
   `TARGETED_DEVICE_FAMILY = "1"`.
5. Assets : icône **1024×1024 sans alpha ni transparence** (`npx capacitor-assets generate --ios`,
   source 1024 déjà dans `assets/`) ; captures iPhone 6,9" (1320×2868 / 2868×1320).
6. **Info.plist** : `ITSAppUsesNonExemptEncryption = false` (le traffic est du TLS exempté — sinon
   questionnaire de conformité export à remplir à chaque version). ATS : rien à ouvrir, le backend
   est déjà HTTPS (le HTTP `10.0.2.2` est Android-only, aucune exception ATS à ajouter → bien).
7. **PrivacyInfo.xcprivacy** (manifeste de confidentialité) : obligatoire pour les uploads 2026 ;
   erreurs typiques ITMS-91053 / ITMS-91061 si les *required reason APIs* (ex. UserDefaults `CA92.1`)
   ne sont pas déclarés. Déclarer les domaines contactés (`Ardoise.ouiouibaguette.fr`) et « non
   suivie » (pas de tracking).
8. **App Privacy** (questionnaire App Store Connect) + **questionnaire d'âge** (barème Apple
   renouvelé depuis le 31 janvier 2026) + politique de confidentialité en dur dans l'app (§5.1.1).
9. **Guideline 4.2 « Minimum Functionality »** — le risque n°1 pour une app WebView :
   « *Your app should include features, content, and UI that elevate it beyond a repackaged
   website. If your app is not particularly useful, unique, or "app-like," it doesn't belong on the
   App Store.* » Capacitor n'est pas interdit, mais un simple navigateur vers le PWA est rejetable.
   À ajouter **avant** soumission iOS :
   - notifications push natives (`@capacitor/push-notifications` + intégration APNs côté Rust,
     le serveur a déjà la table `push_subscriptions` et le module push — c'est du côté serveur un
     travail d'adaptation APNs, pas un départ de zéro) ;
   - `@capacitor/haptics` (le `navigator.vibrate` actuel, `src/lib/haptics.ts:7`, **ne fait rien
     sur iOS** → le retour haptique est absent de l'app iOS) ;
   - export qui fonctionne en natif (`@capacitor/filesystem` / `@capacitor/share`) ;
   - écran/état hors-ligne explicite, navigation pensée pour le pouce, share sheet, deep links
     (Universal Links via AASA sur `Ardoise.ouiouibaguette.fr/.well-known/`).
   Et **le dire dans les notes d'App Review** (2.1 : services backend live + compte/mode démo ;
   Ardoise n'a pas de compte → expliquer que l'accès est ouvert par clé embarquée, et prévenir que
   les testeurs Apple créeront des groupes visibles sur l'instance).
10. **TestFlight** d'abord (builds valides 90 jours, internes puis externes jusqu'à 10 000 testeurs)
    → c'est l'équivalent du closed test Play, sans les 14 jours imposés.
11. Dons : **Apple est plus strict que Google.** Les dons in-app passent par « Apple Pay for
    Nonprofits » (inscription organisme, US via Candid) — un bouton PayPal personnel dans l'app est
    un risque de rejet sous 3.1.1 (biens/services numériques hors IAP). Voir §5.

À ne **pas** faire : pipeline de mise à jour OTA de la couche web pour les builds des stores
(guideline 2.5.2 « no downloading or installing executable code »). Les updates iOS passent par
TestFlight/App Store. Le PWA web garde ses mises à jour SW.

## 5. Durcissement « airtight » — classé par impact

**Impact élevé**
1. **Aucune limitation de débit nulle part.** Les champs `MAX_GROUPS_PER_KEY`, `MAX_OPS_PER_GROUP`,
   `MAX_WRITES_PER_MIN`, `MAX_SSE_PER_KEY` (`rust/src/main.rs:76-79,106-109`) ne sont **lus que
   dans la config, jamais utilisés** (0 call site). Avec une **APP_KEY publique embarquée dans
   l'APK et dans le bundle JS**, n'importe qui peut : créer des groupes à l'infini, poster des ops
   à l'infini, ouvrir des flux SSE à l'infini. C'est la surface d'abus réelle de l'app.
   Fix minimal : limiter par IP (Caddy `rate_limit`, ou middleware axum) + appliquer les quotas
   existants (groupes par clé, écrites/min). Le correctif Caddy est déployable sans toucher au code.
2. **`GET /groups/resolve/{share_code}` renvoie le `group_token`** (`group_out`, main.rs) à tout
   porteur de l'APP_KEY publique. Le secret d'un groupe = son code de partage à **8 caractères**
   (alphabet 29 → ≈ 4,1e11 combinaisons, OsRng : correct) présenté en QR/texte dans l'UI. Sans
   limitation de débit, un code deviné ou aperçu = accès complet au groupe, et **aucune rotation /
   révocation possible** du token ni du code. Fix : throttle sur resolve + rotation du token/code
   (« régénérer le partage ») + ne pas afficher le token nulle part.
3. **`allowBackup="true"` sans `dataExtractionRules`** (AndroidManifest.xml:3, aucune règle de
   backup) : avec targetSdk 36, les données de l'app — donc **localStorage/IndexedDB, soit la
   clé de groupe `sk_g_…` et les clés API** — partent dans la sauvegarde cloud Google et dans le
   transfert appareil→appareil. Fix : `allowBackup="false"` ou `dataExtractionRules`/`fullBackupContent`
   excluant les données WebView. Côté iOS : même problème via sauvegarde iCloud → envisager
   Keychain pour les tokens.
4. **Comparaison de token non à temps constant** : `if token != g.group_token` (main.rs:173) alors
   que `ct_eq()` existe (main.rs:114). Secondaire (secrets 256 bits) mais incohérent : utiliser `ct_eq`.
5. **Aucune politique de confidentialité ni page de suppression des données.** Les tombstones de
   suppression de groupe (`sync/fold.ts` : « DELETE IS TERMINAL ») ne purgent pas les lignes côté
   serveur. Pour un service hébergé en France : RGPD (droit à l'effacement) + Data Safety Play +
   App Privacy Apple. Fix : endpoint/`cron` de purge (ex. supprimer les groupes sans activité depuis
   N mois + purge des ops marqués supprimés) et le documenter dans la politique.
6. **Politique des deux stores sur les dons** : bouton PayPal dans l'app = risque de rejet des deux
   côtés (Play §4 avec exception non-lucratif ; Apple 3.1.1 avec exception organisme vérifié).
   Voir la décision §6.

**Impact moyen**
7. **Aucune CI/CD** : pas de `.github`/`.forgejo`, `dist/` gitignoré, 0 tag. Les artefacts de store
   sont produits à la main depuis le poste → non reproductibles, non rattachables à un commit.
   Fix : pipeline (Forgejo Actions ou GitHub) qui construit, passe les 33+200 tests, bump
   versionCode depuis un tag, publie l'AAB en artefact ; et la version iOS via runner macOS.
8. **Aucun reporting de crash/monitoring** : pas de Sentry/PostHog, pas de Play « Android vitals »
   activé. En prod, un crash sur un téléphone d'utilisateur est invisible. Fix : Android vitals
   (Console, gratuit) + un minimum de logs structurés côté service + optionnellement Sentry (à
   déclarer dans Data Safety/App Privacy si activé).
9. **`minifyEnabled false`** (build.gradle) : pas d'obfuscation, code JS déjà minifié par Vite mais
   le Java Capacitor reste brut, et le bundle contient l'APP_KEY en clair. Acceptable (clé semi
   publique par design), mais **ne jamais mettre un secret privé là-dedans** ; ajouter un test qui
   vérifie que la clé embarquée ≠ `API_KEY` owner.
10. **Audit de sécurité obsolète** : `context/security-audit.md` et `red-team-report.md` (27 août)
    décrivent la stack **FastAPI + Docker + MariaDB**. La rewrite Rust + SQLite n'a **jamais été
    re-auditiée** (les findings SSRF push, quotas, masquage `.env` étaient du code Python ; le
    module push Rust a-t-il la même validation d'endpoint ?). À refaire sur `rust/src`.
11. **Aucune instrument test Android** : `android/app/src/androidTest` existe (squelette Capacitor)
    mais sans test réel ; la validation mobile est 100 % manuelle sur émulateur. Les scripts
    `scripts/test-capacitor-app-emulators` (skill projet) existent : à en faire un test rejouable.

**Impact faible / hygiène**
12. 4 avertissements `oxlint only-export-components` (DonationsDialog, button) — hygiène React.
13. Tooling debug dans le binaire prod (`main.rs:777-794`, `input.json`/`out.bin`) : à sortir du
    binaire (feature flag ou binaire séparé).
14. `me.ts:27` `localStorage.setItem` non protégé (quota dépassé = exception) là où le reste est
    try/catch.
15. CORS : si `CORS_ORIGINS` est vide, le serveur part en `Any` (main.rs:846-847). Prod : valorisée,
    OK ; mais le fallback silencieux « wildcard » est un piège au prochain déploiement.

## 6. Décisions à trancher (blocking pour la suite)

- A. Mac disponible pour iOS, ou CI macOS (runner payant sur repo privé) ?
- B. Compte Apple : individuel ou organisation (organisation = D-U-N-S) ?
- C. Dons : (1) bouton masqué dans les bundles stores + lien sur les fiches/site [recommandé],
  (2) bouton partout en assumant le risque de rejet, (3) structure associative/organisme vérifié
  pour des dons légaux dans les deux stores ?
- D. iOS : iPhone seul ou universel (iPad) ?
- E. Publication Play : directe production (si compte ancien) ou interne → fermé 14 j → production ?
- F. Durcissement : implémenter tout §5 tout de suite avant l'upload Play, ou publier d'abord en
  track fermé puis durcir ?

## 7. Ordre recommandé (conservatoire)

1. Serveur : pousser les commits + `scripts/deploy.sh` + régler `capacity_tiers` + vérifier
   `/system/stats` (l'app livrée est déjà alignée sur ce format).
2. Page politique de confidentialité réelle + page contact/support (bloque les deux stores).
3. Correctifs sécurité §5.1-5.3 (rate limit Caddy + quotas réels, backup/dataExtractionRules,
   `ct_eq`, throttle resolve) + tests de régression.
4. Fix BACK/dialogs + export natif (sinon boutons cassés en public).
5. Upload AAB en **track interne Play** (12 testeurs si compte récent) pendant la rédaction des
   fiches Data safety / classification / captures.
6. En parallèle : ouvrir le chemin iOS (compte 99 USD + Mac/CI), `cap add ios`, haptics/push
   natifs, PrivacyInfo.xcprivacy, TestFlight.
