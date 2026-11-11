# 10 — Runbook : mettre le serveur Rust à jour AVANT les correctifs (2026-11-11)

But : aligner la prod sur `a19646a` (capacity ladder) pour que l'AAB déjà construit
(`dist/Ardoise-v1.0.0.aab`, hash bundle `index-D5AlneTw.js`) parle le bon format avec le serveur,
et avoir une base testable avant les chantiers de durcissement.

État de départ vérifié depuis ce poste (11/11) :
- `origin/main == HEAD == a19646a` → commits poussés.
- `pi` (192.168.25.7) **joignable** depuis cette machine (ne l'était pas le 10/11).
- `GET https://Ardoise.ouiouibaguette.fr/api/v1/system/stats` avec APP_KEY → 200 mais
  **sans `capacity_tiers`** → binaire antérieur à `a19646a`.
- Sans clé → 401 → `API_KEY`/`APP_KEY` bien en place dans l'unité systemd.

---

## 1. Sur le serveur (`ssh pi`, repo `/home/mathis/Ardoise`)

```sh
cd /home/mathis/Ardoise
git status --short                 # doit être propre (sinon : git stash, pas de merge à l'aveugle)
git fetch origin && git log -1 --oneline origin/main   # attendu : a19646a
git pull
sh scripts/deploy.sh              # npm install + vite build + cargo build --release + systemctl restart ardoise
```

`deploy.sh` fait `npm install` (pas `ci`) volontairement (lockfile npm 11 vs npm 10) et ne
rebuild PAS le mobile : il ne touche donc pas aux artefacts de store.

## 2. Vérifications (les 4 qui comptent)

```sh
# a) service vivant
systemctl status ardoise --no-pager | head -6
journalctl -u ardoise -n 20 --no-pager          # 0 warning attendu au boot

# b) l'API répond en JSON (et pas le HTML de la SPA)
curl -s -H "X-API-Key: $APP_KEY" https://Ardoise.ouiouibaguette.fr/api/v1/system/stats

# c) la capacité en paliers est bien là : les 3 champs doivent exister
curl -s -H "X-API-Key: $APP_KEY" https://Ardoise.ouiouibaguette.fr/api/v1/system/stats \
  | grep -o 'capacity_tiers\|next_tier_at\|next_tier_users' | sort -u

# d) l'APP_KEY ne peut PAS toucher l'admin (403 attendu, jamais 200)
curl -s -o /dev/null -w '%{http_code}\n' -X POST -H "X-API-Key: $APP_KEY" \
  -H 'Content-Type: application/json' -d '{"amount":1}' \
  https://Ardoise.ouiouibaguette.fr/api/v1/system/stats/capacity-tiers
```

Si (c) est vide : l'unité systemd pointe un autre binaire/repertoire — vérifier
`Environment=` / `ExecStart=` dans `/etc/systemd/system/ardoise.service`.

## 3. Régler la table des paliers (owner uniquement)

```sh
curl -s -X POST -H "X-API-Key: $API_KEY_OWNER" -H 'Content-Type: application/json' \
  -d '{"tiers":[{"at":0,"users":80000},{"at":12,"users":120000},{"at":30,"users":200000}]}' \
  https://Ardoise.ouiouibaguette.fr/api/v1/system/stats/capacity-tiers
```

Validations serveur : liste non vide, ≤ 32 paliers, `at ≥ 0` fini, `users ≥ 0`, montants uniques.
Le remplacement est transactionnel (BEGIN/DELETE/INSERT/COMMIT, ROLLBACK sinon) → pas d'état
intermédiaire possible.

## 4. Contrôles environnement dans l'unité (à confirmer une fois)

```sh
systemctl show ardoise -p Environment
```

Attendu :
- `APP_KEY=<la clé publique embarquée dans l'AAB>` (celle qui a donné 200 en (b))
- `CORS_ORIGINS=http://localhost:3060,http://localhost:8065,https://localhost`
  — **`https://localhost` est l'origine de la WebView Capacitor** ; absent → le SSE temps réel
  retombe en polling 20 s (ça marche, mais l'app est molle). Le template du repo contient déjà
  cette valeur ; l'unité live doit l'avoir.
- `DATA_FILE=/home/mathis/ardoise-data/ardoise.db` dont le **dossier parent existe**
  (le binaire ne le crée pas).

## 5. Test de l'app mobile contre la vraie prod (le test qui manque encore)

L'app n'a jamais été testée contre `Ardoise.ouiouibaguette.fr` (les tests émulateurs visaient le
backend local `10.0.2.2:8065`). Après le déploiement :

```sh
# build prod déjà conforme :
cd ~/Work/Ardoise/frontend-react && npm run build:mobile:prod
cd android && ./gradlew assembleRelease --no-daemon
# puis installer sur l'émulateur et vérifier : groupe -> partage -> QR -> panneau Dons avec
# « capacite 80 000 » (et non « objectif 100 » = preuve que l'app parle bien le nouveau format)
```

Vérifs attendues : heartbeat qui fait monter `monthly_users` (1 par groupe et par mois),
`users_capacity = 80000` à 0 €, barre vers `next_tier_at`.

## 6. Rollback

```sh
cd /home/mathis/Ardoise
git log --oneline -5                    # noter le commit précédent (28f6fdb ou 9f46e2f)
git checkout <commit> && sh scripts/deploy.sh
# remise en état : git checkout main (la table capacity_tiers reste en base, sans effet si
# l'ancien binaire ne la lit pas)
```

La base SQLite n'est pas migrée de façon destructive : `capacity_tiers` est additive
(`CREATE TABLE IF NOT EXISTS` + seed si vide), donc un retour en arrière est sans perte.

## 7. Ce qui est déclenché juste après (chantiers validés le 11/11)

Dans l'ordre prévu, chacun avec son test de régression discrimination avant/après :

1. **Rate limiting + quotas réels** (`MAX_GROUPS_PER_KEY`, `MAX_OPS_PER_GROUP`,
   `MAX_WRITES_PER_MIN`, `MAX_SSE_PER_KEY` aujourd'hui déclarés et jamais utilisés) + throttle sur
   `GET /groups/resolve/{share_code}` (8 caractères, alphabet 29) et rotation code/token.
   Option rapide sans code : `rate_limit` dans le Caddyfile amont —
   à décider code-vs-proxy, ou les deux (defense in depth).
2. **Backup & tokens** : `android:allowBackup` + `dataExtractionRules`/`fullBackupContent`
   (les `sk_g_…` et clés API ne doivent pas partir en sauvegarde cloud / transfert d'appareil),
   `ct_eq` pour la comparaison de token de groupe (`main.rs:173`).
3. **Pages légale + purge** : vraie page politique de confidentialité (Play + Apple 5.1.1 « dans
   l'app »), page contact/support, purge serveur des groupes/ops supprimés ou inactifs (RGPD).
4. **Bugs mobile + release** : BACK qui ferme les dialogues (targetSdk 36 → OnBackInvokedDispatcher,
   `onBackPressed` déprécié), export JSON/CSV en natif (`lib/export.ts` : `Blob` + `<a download>`
   non géré en WebView), tags git + bump `versionCode`, CI de build.

**Décision don (11/11) : bouton PayPal conservé dans les builds des stores.** Risque assumé :
Play Payments §4 (exception organismes non lucratifs vérifiés) et Apple 3.1.1 (dons in-app
autorisés via Apple Pay for Nonprofits seulement). Mitigation à garder sous la main si refus :
`VITE_DONATION_URL=` vide au build store + lien sur la fiche Play / App Store et sur le site.
