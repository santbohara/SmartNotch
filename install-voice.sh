#!/bin/sh
# Installs Piper, a natural offline voice, for Notch Island's spoken clock chime (Linux, x86_64).
#
#   ./install-voice.sh                the female voice (about 90 MB to download)
#   ./install-voice.sh male           the male voice
#   ./install-voice.sh female male    both
#   ./install-voice.sh --uninstall    remove Piper and its voices
#
# Everything goes into ~/.local/share/NotchIsland/piper; nothing else on the system changes.
# Piper is MIT licensed; both voices (LJ Speech, John) were made from public domain recordings.
set -eu

dir="${XDG_DATA_HOME:-$HOME/.local/share}/NotchIsland/piper"
engine_url=https://github.com/rhasspy/piper/releases/download/2023.11.14-2/piper_linux_x86_64.tar.gz
engine_sha=a50cb45f355b7af1f6d758c1b360717877ba0a398cc8cbe6d2a7a3a26e225992
voices_url=https://huggingface.co/rhasspy/piper-voices/resolve/main/en/en_US

if [ "${1:-}" = --uninstall ]; then
    rm -rf "$dir/engine"
    rm -f "$dir"/female.onnx "$dir"/female.onnx.json "$dir"/male.onnx "$dir"/male.onnx.json
    rmdir "$dir" 2>/dev/null || true
    echo "Piper removed."
    exit 0
fi
[ $# -gt 0 ] || set -- female
for voice in "$@"; do
    case $voice in
        female | male) ;;
        *) echo "Unknown voice: $voice (female or male)" >&2; exit 1 ;;
    esac
done
if [ "$(uname -m)" != x86_64 ]; then
    echo "This script only knows the x86_64 version of Piper." >&2
    exit 1
fi

mkdir -p "$dir"
tmp=$(mktemp -d "$dir/.download.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' INT TERM

# get URL SHA256 NAME: download into $tmp and check it
get() {
    echo "Downloading $3 ..."
    curl -fL --progress-bar -o "$tmp/$3" "$1"
    if ! echo "$2  $tmp/$3" | sha256sum -c - >/dev/null 2>&1; then
        echo "$3 is not the expected file; nothing was installed from it." >&2
        exit 1
    fi
}

if [ ! -x "$dir/engine/piper" ]; then
    get "$engine_url" "$engine_sha" piper.tar.gz
    mkdir "$tmp/engine"
    tar -xzf "$tmp/piper.tar.gz" -C "$tmp/engine" --strip-components=1 --no-same-owner
    rm -rf "$dir/engine"
    mv "$tmp/engine" "$dir/engine"
fi
for voice in "$@"; do
    if [ "$voice" = female ]; then
        path=ljspeech/medium/en_US-ljspeech-medium.onnx
        sha=6f52a751e2349abe7a76735eb09dc1875298c77ea2342ffd2fef79ff81b87f22
        json=141d612cc0a95ed7efc1ca936b845c2364967f2e9217c5dbfcf69fc4d6c65860
    else
        path=john/medium/en_US-john-medium.onnx
        sha=789c6c875726e627ddee93d51d8727859abe9c091c3d141591f4b83c2072e988
        json=af60f177b6b550f3d7a302720c0fb89e7f94a82b5dca464775ef63b1c69ba09a
    fi
    [ -f "$dir/$voice.onnx" ] && continue
    get "$voices_url/$path.json" "$json" "$voice.onnx.json"
    get "$voices_url/$path" "$sha" "$voice.onnx"
    mv "$tmp/$voice.onnx.json" "$dir/"
    mv "$tmp/$voice.onnx" "$dir/" # last: the app looks for this file
done
echo "Done. Press Play in Settings > Sounds to hear it."
