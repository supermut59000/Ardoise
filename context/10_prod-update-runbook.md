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

## 8. Deuxième déploiement — durcissement pré‑store (`49ae1a2`, poussé le 2026‑11‑11)

Ce que ce commit apporte côté serveur : budgets par client (rate limiting), plafonds de
charge (5000 ops/requête, `MAX_OPS_PER_GROUP`, streams SSE par client), la page
`/privacy.html` servie par le binaire, et la maintenance `ardoise purge`.

```sh
cd /home/mathis/Ardoise          # ou le chemin réel du repo sur la machine qui sert Ardoise
git pull                                        # attendu : a19646a..49ae1a2
sh scripts/deploy.sh                            # npm + vite build + cargo build + restart
```

### Vérifications

```sh
# 1. la page légale existe vraiment (pas le fallback SPA) : HTML, ~9 Ko, texte attendu
curl -s -o /tmp/p.html -w '%{http_code} %{content_type} %{size_download}\n' \
  https://Ardoise.ouiouibaguette.fr/privacy.html
grep -o "politique de confidentialit" /tmp/p.html | head -1

# 2. les endpoints classiques répondent toujours
systemctl restart ardoise && sleep 2
curl -s -H "X-API-Key: $APP_KEY" https://Ardoise.ouiouibaguette.fr/api/v1/system/stats | head -c 200
journalctl -u ardoise -n 10 --no-pager

# 3. le budget « resolve » est vivant (2 lookups = 404 normaux, attention : le 3e dans la
#    même minute vient compter dans le bucket de CETTE IP ; ne pas insister)
for i in 1 2; do curl -s -o /dev/null -w "%{http_code} " \
  -H "X-API-Key: $APP_KEY" https://Ardoise.ouiouibaguette.fr/api/v1/groups/resolve/ZZZZZZZZ; done; echo
```

### Options nouvelles (toutes optionnelles, défauts sûrs)

| Variable | Défaut | Sens (depuis ce commit, elle est RÉELLEMENT appliquée) |
|---|---|---|
| `RATE_LIMIT` | `1` | `0` = éteint (instances LAN, tests de charge) |
| `MAX_WRITES_PER_MIN` | `60` | POST sync/ops/subscribe par client |
| `MAX_RESOLVES_PER_MIN` | `30` | lookups de code de partage par client |
| `MAX_GROUPS_PER_KEY` | `100` | créations de groupes **par client et par heure** |
| `MAX_OPS_PER_GROUP` | `500000` | plafond de stockage d'un groupe (413 au‑delà) |
| `MAX_SSE_PER_KEY` | `20` | streams de réveil simultanés par client |

Note d'identité : sans `X-Forwarded-For` (accès direct, sans Caddy), tout le monde partage
le bucket anonyme `anon`. Derrière Caddy, c'est la **dernière** entrée XFF qui compte — celle
que Caddy a ajoutée, donc pas falsifiable par le client.

### Planifier la purge

```sh
sudo cp deploy/ardoise-purge.service deploy/ardoise-purge.timer /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl start ardoise-purge.service          # DRY-RUN : liste, ne supprime rien
sudo journalctl -u ardoise-purge.service --no-pager
# si la liste est acceptable : éditer ExecStart pour ajouter --apply, puis
sudo systemctl enable --now ardoise-purge.timer
```

La purge lit la base directement (pas de clé API dans le timer) — mais elle prend le verrou
d'écriture SQLite : le timer est calé à 04:15 + délai aléatoire pour cette raison.

## 9. Pre-test émulateur contre la VRAIE prod (2026-11-12) — résultats

APK release (`fr.ouiouibaguette.ardoise`, signature `f21867b6…`) installé sur l'émulateur
Android 14 (1080×2400, AVD `vroomvroom`), build pointe sur `https://Ardoise.ouiouibaguette.fr/api/v1`.
Données de test : groupe « Le week-end lyonnais », 4 participants (Nina, Marco, Yanis, Camille),
6 dépenses, 599,85 €.

| Ce qu'on testait | Résultat |
|---|---|
| Créer un groupe (local) → le partager | ✅ le serveur a émis `groupId=a88db5a1…`, `shareCode=HXBKUJP7`, `token=sk_g_b97m…` |
| Heartbeat MAU | ✅ `/system/stats` → `monthly_users: 1`, `users_capacity: 80000`, `next_tier_at: 12` |
| Panneau Dons lu depuis la prod | ✅ affiche « capacité 80 000 » et « prochain palier : 12,00 € (120 000 utilisateurs) » (pas le libellé legacy « objectif ») |
| Ré-join à zéro (`pm clear` → saisir le code) | ✅ les 6 dépenses et les 4 participants reviennent de la prod — multi-appareils validé |
| BACK depuis le formulaire d'ajout | ✅ ramène sur le groupe au lieu de fermer l'app (et le clavier est fermé avant, comme attendu) |
| Lien « Confidentialité & données » dans l'app | ✅ ouvre un Chrome Custom Tab sur `ardoise.ouiouibaguette.fr` (page **actuellement déployée** : celle avec le contact placeholder — la version corrigée est commitée mais pas encore déployée) |
| Export CSV/JSON | ❌ **cassé, puis corrigé pendant ce test** — voir ci-dessous |

### Trois pièges trouvés sur appareil (et pas en tests unitaires)

1. **`Filesystem.writeFile` sans `encoding`** : le plugin attend du base64 et JETTE l'erreur
   sur une chaîne claire (« If you do not provide encoding and use non-base64 data, an error
   will be thrown »). L'export échouait systématiquement → corrigé avec `Encoding.UTF8`.
   Le test unitaire moquait le plugin et ne pouvait pas voir ça ; le mock reproduit désormais
   la règle du plugin (il échoue si `encoding` manque).
2. **FileProvider sans racine pour le répertoire d'écriture** : `android:
   Failed to find configured root that contains /data/data/.../files/ardoise-….csv` — le
   template Capacitor ne déclarait que `external-path` et `cache-path`. Les cinq racines
   (`external`, `external-files-path`, `external-cache-path`, `files-path`, `cache-path`) sont
   maintenant déclarées → le Share sheet affiche bien « Sharing 1 file ».
3. **Le cache du service worker survit à `adb install -r`** : le code neuf était en place mais
   l'app servait l'ancien bundle (le toast affichait encore l'ancien message). `pm clear` règle
   la question — et c'est exactement ce qu'un utilisateur qui met à jour depuis le Play Store ne
   vivra PAS : à surveiller (le prompt de mise à jour du PWA doit rester juste).

### Ce qu'il reste à faire pour la prod

- Redéployer (`git pull` + `sh scripts/deploy.sh`) : la nouvelle page de confidentialité
  (contact `reslingermathis@gmail.com`) et le toast d'export détaillé ne sont pas encore en ligne.
- Tester sur le téléphone avec le code **HXBKUJP7** (rejoindre « Le week-end lyonnais ») : c'est
  le test multi-appareils réel — créer une dépense sur le téléphone doit la faire apparaître sur
  l'émulateur à la synchro suivante (≤ 20 s ou tout de suite via le wake SSE).
- Nettoyage après : supprimer le groupe de test (menu du groupe → Supprimer le groupe) sur les
  deux appareils, ou le laisser : la purge des 12 mois l'emportera.


## 10. Côté mobile : régénérer l'artefact

L'AAB `dist/Ardoise-v1.0.0.aab` (10/11) ne contient PAS ces correctifs (BACK, export,
backup désactivé, cooldown 429, lien Confidentialité). Sur le poste de dev, **arbre propre** :

```sh
cd ~/Work/Ardoise && scripts/verify.sh            # gate local
scripts/release-mobile.sh 1.0.0                   # sans --allow-dirty pour une vraie release
# -> dist/Ardoise-v1.0.0-1.aab (versionCode 1 encore libre : rien n'a été uploadé)
```


## 11. Chantiers ouverts ce jour‑là — tous fermés le 11/11

Fermés dans cet ordre, chacun avec un test qui discrimine l'ancien et le nouveau comportement :

1. ✅ **Rate limiting + quotas réels** (`MAX_GROUPS_PER_KEY`, `MAX_OPS_PER_GROUP`,
   `MAX_WRITES_PER_MIN`, `MAX_SSE_PER_KEY` déclarés et jamais utilisés) + throttle sur
   `GET /groups/resolve/{share_code}` (8 caractères, alphabet 29) — `7ef36a0`, `1658e58`.
   Defense in depth encore possible : `rate_limit` dans le Caddyfile amont.
   Non fait (choix produit) : la rotation du code/jeton — elle déconnecterait les autres membres.
2. ✅ **Backup & tokens** : `allowBackup="false"` + `xml/data_extraction_rules.xml`, `ct_eq`
   sur le jeton de groupe — `af7cfdf`, `7ef36a0`.
3. ✅ **Pages légale + purge** : `public/privacy.html` (le contact y figure), item de menu dans
   l'app, purge serveur des groupes inactifs (RGPD) — `7c1db17`. Reste : confirmer l'adresse de
   contact et la dénomination de l'éditeur (marquées en commentaire HTML).
4. ✅ **Bugs mobile + release** : BACK ferme les dialogues, export JSON/CSV natif (Filesystem +
   Share), `version_code` + `scripts/release-mobile.sh` + CI — `43aec13`, `c140898`.

**Décision don (11/11) : bouton PayPal conservé dans les builds des stores.** Risque assumé :
Play Payments §4 (exception organismes non lucratifs vérifiés) et Apple 3.1.1 (dons in-app
autorisés via Apple Pay for Nonprofits seulement). Mitigation à garder sous la main si refus :
`VITE_DONATION_URL=` vide au build store + lien sur la fiche Play / App Store et sur le site.
