#!/usr/bin/env bash
# The Tauri v1.5.9 appimage template always invokes wget against the GTK
# plugin's mutable master URL, even when a cache entry exists. Pin the
# exact upstream MIT-licensed script used for the qualified build instead.
# Upstream file revision: tauri-apps/linuxdeploy-plugin-gtk@596310ad881b83cabe8cb47b032232a250ebe5ec
# License: https://github.com/tauri-apps/linuxdeploy-plugin-gtk/blob/596310ad881b83cabe8cb47b032232a250ebe5ec/LICENSE.txt
readonly gtk_sha=7804c9eef13e59bf2783aad9882ef9db8f3f3f9e8d631874b1d348d550a3693f
readonly gtk_revision=596310ad881b83cabe8cb47b032232a250ebe5ec
readonly gtk_file="${RUNNER_TEMP:?}/s2-linuxdeploy-gtk-$gtk_sha.sh"

if [[ "${1:-}" == --prefetch ]]; then
  set -euo pipefail
  curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
    --retry 5 --retry-all-errors --retry-delay 2 --connect-timeout 10 --max-time 35 \
    --output "$gtk_file" \
    "https://raw.githubusercontent.com/tauri-apps/linuxdeploy-plugin-gtk/$gtk_revision/linuxdeploy-plugin-gtk.sh"
  printf '%s  %s\n' "$gtk_sha" "$gtk_file" | sha256sum --check
  exit 0
fi

# This shell function is exported only by the Linux packaging step. A fresh
# Bash (Tauri's generated build_appimage.sh) imports it. All other wget uses
# preserve the standard executable/arguments. Unexpected invocation of
# the mutable GTK URL fails closed instead of fetching different code.
export S2_GTK_PIN_SHA256="$gtk_sha"
export S2_GTK_PIN_FILE="$gtk_file"
wget() {
  local arg
  local url=https://raw.githubusercontent.com/tauri-apps/linuxdeploy-plugin-gtk/master/linuxdeploy-plugin-gtk.sh
  for arg in "$@"; do
    if [[ "$arg" == "$url" ]]; then
      if [[ "$#" != 4 || "$1" != -q || "$2" != -4 || "$3" != -N || "$4" != "$url" ||
            "$(pwd -P)" != "$(realpath -m "${XDG_CACHE_HOME:-$HOME/.cache}/tauri")" ]]; then
        echo "Unexpected mutable GTK plugin request; refusing." >&2
        return 64
      fi
      if ! printf '%s  %s\n' "$S2_GTK_PIN_SHA256" "$S2_GTK_PIN_FILE" | sha256sum --check --status; then
        echo "Pinned GTK plugin verification failed." >&2
        return 65
      fi
      local temp
      temp="$(mktemp --tmpdir=. .s2-gtk.XXXXXX)" || return
      if ! install -m 0700 -- "$S2_GTK_PIN_FILE" "$temp" ||
         ! printf '%s  %s\n' "$S2_GTK_PIN_SHA256" "$temp" | sha256sum --check --status ||
         ! mv -Tf -- "$temp" linuxdeploy-plugin-gtk.sh; then
        rm -f -- "$temp"
        return 66
      fi
      return 0
    fi
  done
  /usr/bin/wget "$@"
}
export -f wget
