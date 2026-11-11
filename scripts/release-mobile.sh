#!/usr/bin/env bash
# Chaine de release mobile Ardoise : LA facon de produire un artefact de store.
#
#   scripts/release-mobile.sh 1.0.0              # versionCode courant (1 pour la 1re upload)
#   scripts/release-mobile.sh 1.0.1 --bump        # versionCode +1 : Google REFUSE un
#                                                 # versionCode deja publie, donc toute
#                                                 # mise a jour passe par --bump
#   scripts/release-mobile.sh 1.0.1 --bump --tag   # + tag git v1.0.1
#
# Pourquoi ce script : `dist/` est gitignore, les builds se font a la main depuis le
# poste, et un AAB envoye a Google n'etait rattache a AUCUN commit. Ici le script
# (1) refuse un arbre sale, (2) fait tourner les tests, (3) met versionName/versionCode
# dans build.gradle, (4) construit AAB+APK, (5) VERIFIE l'artefat (bundletool, aapt2,
# apksigner, allowBackup, permissions) et (6) ecrit la provenance dans
# dist/Ardoise-v<version>.release.json.
#
# Deps : JDK 21 (~/.local/android-tools/jdk21), Android SDK, bundletool
# (~/.local/android-tools/bundletool.jar). Surchargables par env.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FRONT="$ROOT/frontend-react"
ANDROID="$FRONT/android"
CODE_FILE="$ANDROID/version_code"
BUNDLETOOL="${BUNDLETOOL:-$HOME/.local/android-tools/bundletool.jar}"
export JAVA_HOME="${JAVA_HOME:-$HOME/.local/android-tools/jdk21}"
export ANDROID_HOME="${ANDROID_HOME:-$HOME/.local/android-tools/sdk}"
BUILD_TOOLS="$(ls "$ANDROID_HOME/build-tools" | sort -V | tail -1)"
AAPT2="$ANDROID_HOME/build-tools/$BUILD_TOOLS/aapt2"
APKSIGNER="$ANDROID_HOME/build-tools/$BUILD_TOOLS/apksigner"
EXPECTED_APP_ID="fr.ouiouibaguette.ardoise"
EXPECTED_TARGET_SDK=36

VERSION=""
BUMP=false
TAG=false
ALLOW_DIRTY=false
for a in "$@"; do
  case "$a" in
    --bump) BUMP=true ;;
    --tag) TAG=true ;;
    --allow-dirty) ALLOW_DIRTY=true ;;
    -h|--help) sed -n '2,22p' "$0"; exit 0 ;;
    *) VERSION="$a" ;;
  esac
done
if [ -z "$VERSION" ]; then
  echo "usage: scripts/release-mobile.sh <versionName> [--bump] [--tag] [--allow-dirty]" >&2
  exit 2
fi

step() { printf '\n==> %s\n' "$1"; }
die() { printf '\nERREUR : %s\n' "$1" >&2; exit 1; }

cd "$ROOT"

step "0. Outillage"
[ -x "$JAVA_HOME/bin/javac" ] || die "JDK introuvable ($JAVA_HOME)"
[ -x "$AAPT2" ] || die "aapt2 introuvable ($AAPT2)"
[ -f "$BUNDLETOOL" ] || die "bundletool manquant : $BUNDLETOOL (telecharge bundletool-all-*.jar)"
command -v node >/dev/null || die "node manquant"

step "1. Arbre de travail"
# Un artefact de store doit correspondre a un commit. Sans cette regle, on ne peut
# pas repondre a « qu'est-ce qui est en prod ? » apres un incident. Les fichiers
# non suivis ne sont pas controles par git diff : c'est voulu (docs, captures).
if ! git diff --quiet HEAD -- rust frontend-react/src frontend-react/android frontend-react/package.json frontend-react/package-lock.json && [ "$ALLOW_DIRTY" = false ]; then
  git status --short -- rust frontend-react/src frontend-react/android frontend-react/package.json frontend-react/package-lock.json
  die "modifications non commitees : commiter d'abord (ou --allow-dirty pour un test)"
fi
COMMIT="$(git rev-parse HEAD)"
echo "commit : $COMMIT"

step "2. Version"
CODE_NOW=1
[ -f "$CODE_FILE" ] && CODE_NOW="$(tr -d '[:space:]' < "$CODE_FILE")"
CODE="$CODE_NOW"
if [ "$BUMP" = true ]; then CODE=$((CODE_NOW + 1)); fi
echo "versionName=$VERSION versionCode=$CODE (etait $CODE_NOW)"
if [ -f "$ROOT/dist/Ardoise-v${VERSION}.release.json" ]; then
  die "une release $VERSION existe deja : changer de versionName ou --bump"
fi

step "3. Tests (cargo + vitest + tsc)"
(cd "$ROOT/rust" && cargo test --release 2>&1 | tail -3)
(cd "$FRONT" && npm install --no-audit --no-fund >/dev/null && npm run test 2>&1 | grep -E "Test Files|Tests " )
(cd "$FRONT" && npx tsc -b)

step "4. Web prod + sync Capacitor"
(cd "$FRONT" && npm run build:mobile:prod >/dev/null && npx cap sync android 2>&1 | tail -3)

step "5. versionName / versionCode dans build.gradle"
python3 - "$ANDROID/app/build.gradle" "$VERSION" "$CODE" <<'PY'
import re, sys
path, version, code = sys.argv[1], sys.argv[2], sys.argv[3]
src = open(path).read()
# Present (et non « change ») : quand la version demandee est deja celle du
# fichier, la substitution est un no-op — ce n'est pas une erreur.
if not re.search(r'versionCode \d+', src) or not re.search(r'versionName "[^"]*"', src):
    sys.exit("versionCode/versionName introuvables dans build.gradle")
src2 = re.sub(r'versionCode \d+', f'versionCode {code}', src, count=1)
src2 = re.sub(r'versionName "[^"]*"', f'versionName "{version}"', src2, count=1)
open(path, 'w').write(src2)
PY

step "6. Build AAB + APK signes"
(cd "$ANDROID" && ./gradlew --no-daemon bundleRelease assembleRelease 2>&1 | tail -4)
AAB="$ANDROID/app/build/outputs/bundle/release/app-release.aab"
APK="$ANDROID/app/build/outputs/apk/release/app-release.apk"
[ -f "$AAB" ] && [ -f "$APK" ] || die "artefacts absents apres le build"

step "7. Verification de l'artefact"
java -jar "$BUNDLETOOL" validate --bundle="$AAB" > /tmp/release-validate.out 2>&1 || die "bundletool validate a echoue (voir /tmp/release-validate.out)"
if grep -qE "W-[0-9]{4}|E-[0-9]{4}" /tmp/release-validate.out; then
  grep -oE "[WE]-[0-9]{4}" /tmp/release-validate.out | sort | uniq -c
  die "bundletool signale des alertes sur le bundle"
fi
# Sorties capturees dans des FICHIERS, pas pipees dans `grep -q` : grep -q rend la main
# tot, l'outil amont recoit SIGPIPE et, avec `set -o pipefail`, le pipeline « echoue »
# (c'est la regue du guide : ne jamais piper adb/aapt2 sur head/q).
"$AAPT2" dump badging "$APK" > /tmp/release-badging.txt 2>/dev/null || die "aapt2 badging a echoue"
"$AAPT2" dump xmltree "$APK" --file AndroidManifest.xml > /tmp/release-manifest.xml 2>/dev/null || die "aapt2 xmltree a echoue"
grep -q "name='$EXPECTED_APP_ID'" /tmp/release-badging.txt || die "applicationId different de $EXPECTED_APP_ID"
grep -q "versionCode='$CODE'" /tmp/release-badging.txt || die "versionCode pas dans l'artefact"
grep -q "versionName='$VERSION'" /tmp/release-badging.txt || die "versionName pas dans l'artefact"
grep -q "targetSdkVersion:'$EXPECTED_TARGET_SDK'" /tmp/release-badging.txt || die "targetSdk != $EXPECTED_TARGET_SDK (Play le refuse)"
grep -q 'allowBackup.*=false' /tmp/release-manifest.xml \
  || die "allowBackup n'est plus false : les tokens repartiraient dans la sauvegarde Google"
grep -q 'dataExtractionRules' /tmp/release-manifest.xml \
  || die "dataExtractionRules absente de l'artefat"

step "8. Signature"
"$APKSIGNER" verify --print-certs "$APK" > /tmp/release-signing.txt 2>/dev/null || die "apksigner verify a echoue"
grep -E "certificate DN|SHA-256 digest" /tmp/release-signing.txt | sed 's/^/  /'
if grep -q "androiddebugkey" /tmp/release-signing.txt; then
  die "build signe par la CLE DEBUG : android/key.properties absent ? (jamais uploadable)"
fi

step "9. Artefacts + provenance"
mkdir -p "$ROOT/dist"
cp "$AAB" "$ROOT/dist/Ardoise-v${VERSION}-${CODE}.aab"
cp "$APK" "$ROOT/dist/Ardoise-v${VERSION}-${CODE}.apk"
AAB_SHA="$(sha256sum "$ROOT/dist/Ardoise-v${VERSION}-${CODE}.aab" | cut -d' ' -f1)"
APK_SHA="$(sha256sum "$ROOT/dist/Ardoise-v${VERSION}-${CODE}.apk" | cut -d' ' -f1)"
cat > "$ROOT/dist/Ardoise-v${VERSION}.release.json" <<JSON
{
  "versionName": "$VERSION",
  "versionCode": $CODE,
  "commit": "$COMMIT",
  "builtAt": "$(date -u +%FT%TZ)",
  "aab": "dist/Ardoise-v${VERSION}-${CODE}.aab",
  "aabSha256": "$AAB_SHA",
  "apk": "dist/Ardoise-v${VERSION}-${CODE}.apk",
  "apkSha256": "$APK_SHA",
  "targetSdk": $EXPECTED_TARGET_SDK,
  "applicationId": "$EXPECTED_APP_ID"
}
JSON
echo "$CODE" > "$CODE_FILE"
echo "  aab  $AAB_SHA"
echo "  apk  $APK_SHA"

if [ "$TAG" = true ]; then
  step "10. Tag git"
  git tag "v${VERSION}" || die "tag v${VERSION} existe deja"
  echo "  tag v${VERSION} cree (git push origin v${VERSION})"
fi

printf "\nPrêt : uploader dist/Ardoise-v%s-%s.aab dans Play Console (track interne d'abord).\n" "$VERSION" "$CODE"
