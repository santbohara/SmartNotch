#!/bin/sh
# Turn a built Linux binary into a .deb, an .rpm and an AppImage.
#   packaging/build.sh <binary> <version> <output folder>
# Needs nfpm on PATH, and in the environment APPIMAGETOOL (the appimagetool program)
# and APPIMAGE_RUNTIME (the runtime file it puts in front of the AppImage).
set -eu

binary=$(realpath "$1")
export VERSION="$2"
mkdir -p "$3"
out=$(realpath "$3")
here=$(cd "$(dirname "$0")" && pwd)
id=org.notchisland.NotchIsland

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp "$binary" "$stage/notch-island"
cp "$here/$id.desktop" "$here/$id.svg" "$here/nfpm.yaml" "$here/../LICENSE" "$stage/"

cd "$stage"
nfpm package -f nfpm.yaml -p deb -t "$out/"
nfpm package -f nfpm.yaml -p rpm -t "$out/"

app=$stage/AppDir
install -Dm755 notch-island "$app/usr/bin/notch-island"
install -Dm644 $id.desktop "$app/usr/share/applications/$id.desktop"
install -Dm644 $id.svg "$app/usr/share/icons/hicolor/scalable/apps/$id.svg"
install -Dm644 LICENSE "$app/usr/share/licenses/notch-island/LICENSE"
cp $id.desktop $id.svg "$app/"
ln -s $id.svg "$app/.DirIcon"
ln -s usr/bin/notch-island "$app/AppRun"
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$APPIMAGETOOL" --no-appstream \
    --runtime-file "$APPIMAGE_RUNTIME" "$app" "$out/notch-island-$VERSION-x86_64.AppImage"
