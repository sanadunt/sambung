#!/usr/bin/env bash
# Membuat DMG universal (Apple silicon + Intel) dari build NectarLink sendiri,
# dengan nama dan ikon sendiri ("Sambung"), memakai Qt resmi dari ~/Qt.
#
# Kenapa bukan desktop/packaging/macos/build-dmg.sh milik proyeknya:
# - skrip itu membangun satu arsitektur saja;
# - dengan Qt dari Homebrew hasilnya hanya jalan di macOS yang sama dengan
#   Mac pembuatnya;
# - kebijakan merek NectarLink meminta versi modifikasi yang dibagikan memakai
#   nama dan ikon sendiri.
#
# Pemakaian:  bash sambung/buat-dmg-sambung.sh   (dari akar repo)
# Hasil:      dist/Sambung-<versi>-macos-universal.dmg

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="${REPO:-$(cd "${ROOT}/.." && pwd)}"
QT="${QT_ROOT_DIR:-${HOME}/Qt/6.12.1/macos}"
NAME="${NAME:-Sambung}"
BUNDLE_ID="${BUNDLE_ID:-app.sambung.desktop}"
VERSION="${VERSION:-0.1.6-custom.2}"
BUNDLE_VERSION="${VERSION%%-*}"
TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)

for tool in "${QT}/bin/qmake" "${QT}/bin/macdeployqt" "${QT}/bin/lrelease"; do
    [[ -x "${tool}" ]] || { echo "error: ${tool} tidak ada; pasang Qt resmi ke ${QT}" >&2; exit 1; }
done
[[ -f "${ROOT}/sambung-icon.png" ]] || { echo "error: sambung-icon.png tidak ada" >&2; exit 1; }
[[ -f "${ROOT}/BACA-SAYA.txt.in" ]] || { echo "error: BACA-SAYA.txt.in tidak ada" >&2; exit 1; }

# macOS minimum yang dituntut Qt menentukan macOS minimum seluruh app.
min_os() {
    otool -l "$1" | awk '/LC_BUILD_VERSION/{f=1} f&&/minos/{print $2; f=0}' | sort -t. -k1,1n -k2,2n | tail -1
}
MIN_OS="${MIN_OS:-$(min_os "${QT}/lib/QtCore.framework/Versions/A/QtCore")}"
echo "Qt: $("${QT}/bin/qmake" -query QT_VERSION), macOS minimum ${MIN_OS}"

export QMAKE="${QT}/bin/qmake"
export QT_ROOT_DIR="${QT}"
export PATH="${QT}/bin:${PATH}"
export MACOSX_DEPLOYMENT_TARGET="${MIN_OS}"
# Terpisah dari target/ biasa, yang dibangun dengan Qt lain.
export CARGO_TARGET_DIR="${REPO}/target-universal"

for target in "${TARGETS[@]}"; do
    echo "== Build ${target} =="
    (cd "${REPO}" && cargo build --release --locked --target "${target}" -p nectarlink-desktop -p nectarlink-mcp)
done

STAGE="$(mktemp -d -t sambung-macos-XXXXXX)"
trap 'rm -rf "${STAGE}"' EXIT
APP="${STAGE}/${NAME}.app"
mkdir -p "${APP}/Contents/MacOS" "${APP}/Contents/Resources"

# Satu program untuk dua arsitektur.
for bin in nectarlink-desktop nectarlink-agent; do
    lipo -create \
        "${CARGO_TARGET_DIR}/aarch64-apple-darwin/release/${bin}" \
        "${CARGO_TARGET_DIR}/x86_64-apple-darwin/release/${bin}" \
        -output "${APP}/Contents/MacOS/${bin}"
    chmod 0755 "${APP}/Contents/MacOS/${bin}"
done

count=0
for ts in "${REPO}"/desktop/app/i18n/nectarlink_*.ts; do
    "${QT}/bin/lrelease" -silent "${ts}" -qm "${APP}/Contents/Resources/$(basename "${ts%.ts}").qm"
    count=$((count + 1))
done
echo "Terjemahan: ${count}"

PLIST="${APP}/Contents/Info.plist"
sed -e "s/@VERSION@/${VERSION}/g" -e "s/@BUNDLE_VERSION@/${BUNDLE_VERSION}/g" \
    -e "s/<string>NectarLink \(.*\)<\/string>/<string>${NAME} \1<\/string>/" \
    "${REPO}/desktop/packaging/macos/Info.plist.in" > "${PLIST}"
plist() { /usr/libexec/PlistBuddy -c "$1" "${PLIST}"; }
plist "Set :CFBundleName ${NAME}"
plist "Set :CFBundleDisplayName ${NAME}"
plist "Set :CFBundleIdentifier ${BUNDLE_ID}"
plist "Set :CFBundleIconFile ${NAME}.icns"
plist "Set :LSMinimumSystemVersion ${MIN_OS}"
# Terlihat di Finder > Get Info: ini bukan NectarLink resmi.
FORK_NOTE="${NAME} ${VERSION}: fork tidak resmi dari NectarLink (GPL-3.0-or-later). Bukan rilis resmi proyek NectarLink."
plist "Add :CFBundleGetInfoString string ${FORK_NOTE}"
plist "Add :NSHumanReadableCopyright string Berdasarkan NectarLink, (C) 2026 The NectarLink contributors. Fork tidak resmi, GPL-3.0-or-later."

ICONSET="${STAGE}/${NAME}.iconset"
mkdir -p "${ICONSET}"
for size in 16 32 128 256 512; do
    sips -z "${size}" "${size}" "${ROOT}/sambung-icon.png" --out "${ICONSET}/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z "${double}" "${double}" "${ROOT}/sambung-icon.png" --out "${ICONSET}/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "${ICONSET}" -o "${APP}/Contents/Resources/${NAME}.icns"
rm -rf "${ICONSET}"

echo "== Menyalin Qt ke dalam app =="
"${QT}/bin/macdeployqt" "${APP}" -qmldir="${REPO}/desktop/app/qml" -always-overwrite 2>&1 | grep -v "^WARNING" || true

echo "== Memastikan app mandiri =="
python3 -I "${ROOT}/fix_macos_bundle.py" "${APP}"

echo "== Memeriksa arsitektur dan macOS minimum =="
bad=0
while IFS= read -r -d '' file; do
    head -c 4 "${file}" | xxd -p | grep -qE '^(cffaedfe|cafebabe|feedfacf|bebafeca)$' || continue
    archs="$(lipo -archs "${file}" 2>/dev/null || true)"
    if [[ "${archs}" != *arm64* || "${archs}" != *x86_64* ]]; then
        echo "  bukan universal: ${file#"${APP}/"} (${archs})"
        bad=1
    fi
    needs="$(min_os "${file}")"
    if [[ -n "${needs}" && "$(printf '%s\n%s\n' "${needs}" "${MIN_OS}" | sort -t. -k1,1n -k2,2n | tail -1)" != "${MIN_OS}" ]]; then
        echo "  menuntut macOS ${needs}: ${file#"${APP}/"}"
        bad=1
    fi
done < <(find "${APP}/Contents" -type f -print0)
[[ "${bad}" -eq 0 ]] || { echo "error: app belum universal atau menuntut macOS lebih baru dari ${MIN_OS}" >&2; exit 1; }
echo "  semua file universal, macOS minimum ${MIN_OS}"

codesign --force --deep --sign - "${APP}"
codesign --verify --deep --strict "${APP}"

ln -s /Applications "${STAGE}/Applications"
sed -e "s/@NAME@/${NAME}/g" -e "s/@VERSION@/${VERSION}/g" -e "s/@MIN_OS@/${MIN_OS}/g" \
    "${ROOT}/BACA-SAYA.txt.in" > "${STAGE}/BACA SAYA.txt"
OUT_DIR="${OUT_DIR:-${REPO}/dist}"
mkdir -p "${OUT_DIR}"
DMG="${OUT_DIR}/${NAME}-${VERSION}-macos-universal.dmg"
rm -f "${DMG}"
hdiutil create -volname "${NAME} ${VERSION}" -srcfolder "${STAGE}" -ov -format UDZO "${DMG}" >/dev/null 2>&1
echo "Selesai: ${DMG}"
