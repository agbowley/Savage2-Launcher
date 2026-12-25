#!/usr/bin/env bash
# Run after the immutable prefetch, before production signing credentials are introduced.
set -euo pipefail
source "$(dirname "$0")/linux-appimage-gtk-pin.sh"
fixture="$(mktemp -d "$RUNNER_TEMP/s2-gtk-test-XXXXXX")"
export XDG_CACHE_HOME="$fixture/cache"
mkdir -p "$XDG_CACHE_HOME/tauri" "$fixture/wrong"
# Never modify the actual prefetched release dependency.
cp -- "$S2_GTK_PIN_FILE" "$fixture/pinned.sh"
export S2_GTK_PIN_FILE="$fixture/pinned.sh"
export gtk_url=https://raw.githubusercontent.com/tauri-apps/linuxdeploy-plugin-gtk/master/linuxdeploy-plugin-gtk.sh
cd "$XDG_CACHE_HOME/tauri"
bash -c 'wget -q -4 -N "$gtk_url"'
printf '%s  %s\n' "$S2_GTK_PIN_SHA256" linuxdeploy-plugin-gtk.sh | sha256sum --check
test "$(stat -c '%a' linuxdeploy-plugin-gtk.sh)" = 700
if bash -c 'wget -q -N "$gtk_url"'; then
  echo "Incorrect GTK wget flags accepted" >&2; exit 1
fi
if (cd "$fixture/wrong"; bash -c 'wget -q -4 -N "$gtk_url"'); then
  echo "Incorrect GTK wget path accepted" >&2; exit 1
fi
printf 'wrong fixture bytes\n' > "$S2_GTK_PIN_FILE"
if bash -c 'wget -q -4 -N "$gtk_url"'; then
  echo "Incorrect GTK script hash accepted" >&2; exit 1
fi
printf '%s  %s\n' "$S2_GTK_PIN_SHA256" linuxdeploy-plugin-gtk.sh | sha256sum --check
bash -c 'wget --version' > "$fixture/wget-version.txt"
grep -q '^GNU Wget' "$fixture/wget-version.txt"
echo "Known immutable GTK plugin, fresh-shell exact invocation and rejection/delegation checks passed."
