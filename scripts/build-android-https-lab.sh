#!/usr/bin/env bash
# Stage a separate lab-only application. Never modify the production source set.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ "$#" -ne 2 || ! -f "$1" || ! -d "$2" ]]; then
  printf 'Usage: %s TEST_CA_PEM EMPTY_STAGING_DIR\n' "$0" >&2
  exit 2
fi
stage="$(cd "$2" && pwd -P)"
[[ "$stage" == "$PWD/.local-dev/"* && -z "$(ls -A "$stage")" ]]
ca="$1"
if [[ -x .local-dev/android/jdk/zulu-17.jdk/Contents/Home/bin/java ]]; then
  d="$PWD/.local-dev/android"
  export JAVA_HOME="${JAVA_HOME:-$d/jdk/zulu-17.jdk/Contents/Home}"
  export ANDROID_HOME="${ANDROID_HOME:-$d/sdk}" ANDROID_USER_HOME="${ANDROID_USER_HOME:-$d/user}"
  export GRADLE_USER_HOME="${GRADLE_USER_HOME:-$d/gradle-home}"
  GRADLE="${GRADLE:-$d/gradle/gradle-8.12.1/bin/gradle}"
fi
: "${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK}"
source="$PWD/apps/mobile/android"
mkdir -p "$stage/app/build" "$stage/app/src/main/res/raw" "$stage/app/src/main/res/xml"
cp "$source"/{build.gradle,settings.gradle} "$stage/"
cp "$source/app/build.gradle" "$stage/app/"
cp -R "$source/app/src/main/." "$stage/app/src/main/"
cp -R "$source/app/build/pfsJni" "$stage/app/build/"
cp "$ca" "$stage/app/src/main/res/raw/pfs_lab_ca.pem"
cat > "$stage/app/src/main/res/xml/pfs_lab_network.xml" <<'EOF'
<network-security-config>
    <domain-config cleartextTrafficPermitted="false">
        <domain>127.0.0.1</domain>
        <trust-anchors>
            <certificates src="@raw/pfs_lab_ca" />
        </trust-anchors>
    </domain-config>
</network-security-config>
EOF
python3 - "$stage" <<'PY'
from pathlib import Path
from sys import argv
base = Path(argv[1]) / "app"
manifest = base / "src/main/AndroidManifest.xml"
manifest.write_text(manifest.read_text().replace(
    '<application ', '<application android:networkSecurityConfig="@xml/pfs_lab_network" ', 1
).replace('android:label="PFS"', 'android:label="PFS HTTPS lab"'))
gradle = base / "build.gradle"
gradle.write_text(gradle.read_text().replace(
    "applicationId 'org.pfs.mobile'", "applicationId 'org.pfs.mobile.httpslab'"
))
PY
"${GRADLE:-gradle}" --offline --no-daemon --project-dir "$stage" :app:assembleDebug
