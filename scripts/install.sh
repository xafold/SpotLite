#!/bin/bash
# Installs SpotLite for this user, without root: the app and the engine with the libraries they run on, in
# ~/.local/lib/spotlite; SpotLite in the app menu and at login; `spotlite` in ~/.local/bin (search from a terminal); and
# the shortcut Ctrl+Shift+Space on COSMIC and GNOME (elsewhere, bind `spotlite-app --panel` to a key yourself: the
# app's own hotkey only reaches X11 windows). Run it again to update: it replaces what it installed.
# From a release download, it installs the files beside it; from a clone, what `cargo build --release` built there.
# With --cli, only the `spotlite` command (the engine and its libraries): no app, tray, panel or shortcut.
# With --from-digup, a DigUp for Linux installed before is moved over (its index, model, settings and shortcut) and
# removed. Without it, DigUp is left as it is.
set -euo pipefail
CLI= FROM_DIGUP=
for argument in "$@"; do
  case $argument in
    --cli) CLI=1 ;;
    --from-digup) FROM_DIGUP=1 ;;
    *) echo "unknown option $argument (there are --cli and --from-digup)" >&2; exit 2 ;;
  esac
done
HERE="$(cd "$(dirname "$0")" && pwd)"
DEST="$HOME/.local/lib/spotlite"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
CONFIG="${XDG_CONFIG_HOME:-$HOME/.config}"
shopt -s nullglob

if [[ -x $HERE/spotlite-app ]]; then   # a release download
  FILES=("$HERE/spotlite-app" "$HERE/spotlite" "$HERE"/lib*.so*)
  ICON="$HERE/spotlite.png"
else                                   # a clone, built
  cd "$HERE/.."
  needed=(engine/target/release/spotlite)
  [[ $CLI ]] || needed+=(app/src-tauri/target/release/spotlite-app)
  for built in "${needed[@]}"; do
    [[ -x $built ]] || { echo "build it first: no $built (see README.md, Build from source)"; exit 1; }
  done
  [[ $CLI ]] || scripts/fetch-layer-shell.sh || echo "no gtk-layer-shell: the panel will be a plain window"
  FILES=(app/src-tauri/target/release/spotlite-app engine/target/release/spotlite Vendor/llama/lib/*.so*
         Vendor/pdfium/lib/libpdfium.so Vendor/gtk-layer-shell/*.so*)
  ICON=app/src-tauri/icons/128x128.png
fi
if [[ $CLI ]]; then   # the engine and the libraries only
  engine_files=()
  for file in "${FILES[@]}"; do [[ $file == *spotlite-app ]] || engine_files+=("$file"); done
  FILES=("${engine_files[@]}")
fi

# What it runs on, from the system (Ubuntu/Debian names).
missing=()
# ldconfig is in /sbin, which isn't on a Debian user's PATH. All of its output is read: no broken pipe.
has_library() { PATH="$PATH:/usr/sbin:/sbin" ldconfig -p 2> /dev/null | grep -F "$1" > /dev/null; }
if [[ ! $CLI ]]; then
  has_library libwebkit2gtk-4.1.so.0 || missing+=(libwebkit2gtk-4.1-0)
  has_library libayatana-appindicator3.so.1 || missing+=(libayatana-appindicator3-1)
fi
has_library libgomp.so.1 || missing+=(libgomp1)   # llama.cpp's threads: the engine can't start without it
has_library libvulkan.so.1 || missing+=(libvulkan1)   # the GPU; without it, the CPU
command -v ffmpeg > /dev/null || missing+=(ffmpeg)
command -v tesseract > /dev/null || missing+=(tesseract-ocr)
if (( ${#missing[@]} )); then
  echo "Install these first (tesseract-ocr is optional: the words in screenshots and scans):"
  echo "  sudo apt install ${missing[*]}"
  has_library libgomp.so.1 || exit 1
  [[ $CLI ]] || { has_library libwebkit2gtk-4.1.so.0 && has_library libayatana-appindicator3.so.1; } || exit 1
fi

# DigUp for Linux before it: SpotLite takes over its index and model (moved, not copied), settings and shortcut, only
# when asked to.
if [[ ! $CLI ]]; then
  if [[ $FROM_DIGUP ]]; then
    if [[ -d $DATA/digup && -e $DATA/spotlite ]]; then
      echo "SpotLite already has files of its own in $DATA/spotlite: DigUp's weren't moved, and nothing was changed." >&2
      exit 1
    fi
    pkill -x digup-shell 2>/dev/null || true
  elif [[ -d $DATA/digup || -d $HOME/.local/lib/digup ]]; then
    echo "DigUp is installed too: it stays as it is. To move its index, model and settings into SpotLite and remove it,"
    echo "run this with --from-digup before SpotLite's first start."
  fi
  pkill -x spotlite-app 2>/dev/null || true
  if [[ $FROM_DIGUP ]]; then
    if [[ -d $DATA/digup ]]; then mv "$DATA/digup" "$DATA/spotlite"; echo "moved DigUp's index and model"; fi
    if [[ -d $CONFIG/com.abdurrahim.DigUp && ! -e $CONFIG/com.xafold.spotlite ]]; then
      mv "$CONFIG/com.abdurrahim.DigUp" "$CONFIG/com.xafold.spotlite"
    fi
    rm -rf "$HOME/.local/lib/digup" "$DATA/com.abdurrahim.DigUp" "$DATA/applications/digup.desktop" \
      "$CONFIG/autostart/digup.desktop"
    if [[ -L $HOME/.local/bin/digup ]]; then rm -f "$HOME/.local/bin/digup"; fi
  fi
fi

# The release's programs need a recent glibc: say so before anything is replaced, not when nothing starts later.
for file in "${FILES[@]}"; do
  if [[ $file == */spotlite ]] && ! why=$("$file" --help 2>&1 > /dev/null); then
    echo "SpotLite can't run on this system: ${why:-the search engine failed to start}" >&2
    [[ $why == *GLIBC_* ]] && echo "It was built for a newer Linux (Ubuntu 24.04 or later). Build it from source: see README.md." >&2
    exit 1
  fi
done

# A running SpotLite has let go of its files; copies are renamed into place, so a running binary is never written to.
mkdir -p "$DEST"
put() { cp -a "$1" "$DEST/.$(basename "$1").new" && mv -f "$DEST/.$(basename "$1").new" "$DEST/$(basename "$1")"; }
for file in "${FILES[@]}"; do put "$file"; done
# `spotlite search …` in a terminal (and for agents): the engine on the PATH, beside its libraries through the link.
mkdir -p "$HOME/.local/bin"
ln -sfn "$DEST/spotlite" "$HOME/.local/bin/spotlite"
if [[ $CLI ]]; then
  echo "spotlite installed in $DEST, linked from ~/.local/bin/spotlite. Next:"
  echo "  spotlite download-model                 # the model, about 865 MB, once"
  echo "  spotlite index ~/Documents ~/Pictures   # your folders; run it again to read new and changed files"
  echo "  spotlite search \"what you remember\""
  exit 0
fi
cp "$ICON" "$DEST/spotlite.png"

# WebKitGTK 2.52 spins forever (a blank window) on web fonts its font cache lists without a style: a fresh cache
# lists them properly.
[[ -d $DATA/fonts ]] && fc-cache -f "$DATA/fonts" || true

ENTRY="[Desktop Entry]
Type=Application
Name=SpotLite
Comment=Search your files by what's in them
Icon=$DEST/spotlite.png
Terminal=false
Categories=Utility;
StartupNotify=false"
mkdir -p "$DATA/applications" "$CONFIG/autostart"
printf '%s\nExec="%s" --panel\n' "$ENTRY" "$DEST/spotlite-app" > "$DATA/applications/spotlite.desktop"
printf '%s\nExec="%s"\nX-GNOME-Autostart-enabled=true\n' "$ENTRY" "$DEST/spotlite-app" > "$CONFIG/autostart/spotlite.desktop"

# The shortcut. COSMIC keeps custom ones in one RON map, `{ (modifiers: […], key: "…"): Spawn("…"), … }`, written over
# several lines or on one. SpotLite's goes first in the map and everything else stays as it is, letter for letter. One
# that's there already stays too (its keys may have been changed).
# `without PROGRAM FILE`: the map without the entries that name PROGRAM. Fails when FILE isn't such a map.
without() {
  awk -v program="$1" '
    { text = text $0 "\n" }
    END {
      n = length(text); depth = 0; entry = ""; out = ""; open = 0
      for (i = 1; i <= n; i++) {
        c = substr(text, i, 1); two = substr(text, i, 2)
        if (two == "//") { j = index(substr(text, i), "\n"); c = substr(text, i, j - 1); i += j - 2 }
        else if (two == "/*") { j = index(substr(text, i), "*/"); if (!j) exit 1; c = substr(text, i, j + 1); i += j }
        else if (c == "\"") {
          for (j = i + 1; j <= n && substr(text, j, 1) != "\""; j++) if (substr(text, j, 1) == "\\") j++
          if (j > n) exit 1
          c = substr(text, i, j - i + 1); i = j
        }
        else if (c == "{" || c == "[" || c == "(") {
          if (++depth == 1) { if (c != "{" || open) exit 1; open = 1; out = out entry c; entry = ""; continue }
        }
        else if (c == "}" || c == "]" || c == ")") {
          if (depth == 1) { if (c != "}") exit 1; if (!index(entry, program)) out = out entry; else out = out "\n"; entry = "" }
          if (--depth < 0) exit 1
        }
        else if (c == "," && depth == 1) { if (!index(entry, program)) out = out entry c; entry = ""; continue }
        entry = entry c
      }
      if (depth != 0 || !open) exit 1
      printf "%s", out entry
    }' "$2"
}
SHORTCUTS="$CONFIG/cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom"
if [[ -d $CONFIG/cosmic ]]; then
  # The command is run by a shell: a home folder with a space in its name needs quotes.
  COMMAND="$DEST/spotlite-app --panel"
  [[ $DEST == *[!A-Za-z0-9_/.@+-]* ]] && COMMAND="'$DEST/spotlite-app' --panel"
  LINE="    (modifiers: [Ctrl, Shift], key: \"space\"): Spawn(\"$COMMAND\"),"
  mkdir -p "$(dirname "$SHORTCUTS")"
  added=1
  if [[ ! -s $SHORTCUTS ]]; then
    printf '{\n%s\n}\n' "$LINE" > "$SHORTCUTS"
  elif [[ $FROM_DIGUP ]] || ! grep -q 'spotlite-app' "$SHORTCUTS"; then
    # DigUp's own goes when DigUp does. (A name no entry has leaves the map whole: this only checks that it's a map.)
    if without "$([[ $FROM_DIGUP ]] && echo digup-shell || echo spotlite-app)" "$SHORTCUTS" > "$SHORTCUTS.new"; then
      cp -p "$SHORTCUTS" "$SHORTCUTS.before-spotlite"
      if ! grep -q 'spotlite-app' "$SHORTCUTS.new"; then
        LINE="$LINE" awk '!done && match($0, /^[^\/"]*\{/) {
          print substr($0, 1, RLENGTH); print ENVIRON["LINE"]; rest = substr($0, RLENGTH + 1); if (rest != "") print rest
          done = 1; next } { print }' "$SHORTCUTS.new" > "$SHORTCUTS.new2"
        mv "$SHORTCUTS.new2" "$SHORTCUTS.new"
      fi
      mv "$SHORTCUTS.new" "$SHORTCUTS"
    else
      rm -f "$SHORTCUTS.new"
      added=
    fi
  fi
  if [[ $added ]]; then
    echo "shortcut: Ctrl+Shift+Space (COSMIC Settings → Keyboard → Custom Shortcuts)"
  else
    echo "shortcut: your COSMIC shortcuts file isn't one this script can read, so it was left alone. Add one yourself in"
    echo "  COSMIC Settings → Keyboard → Custom Shortcuts: $COMMAND"
  fi
# GNOME: a custom keybinding of its own, added to the list.
elif command -v gsettings > /dev/null && gsettings list-schemas 2>/dev/null | grep -q media-keys; then
  KEYS=org.gnome.settings-daemon.plugins.media-keys
  ENTRY_PATH=/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/spotlite/
  LIST=$(gsettings get $KEYS custom-keybindings)
  NEW_BINDING=
  if [[ $LIST != *"$ENTRY_PATH"* ]]; then
    NEW_BINDING=1
    if [[ $LIST == "@as []" || $LIST == "[]" ]]; then LIST="['$ENTRY_PATH']"; else LIST="${LIST%]}, '$ENTRY_PATH']"; fi
    gsettings set $KEYS custom-keybindings "$LIST"
  fi
  BINDING="$KEYS.custom-keybinding:$ENTRY_PATH"
  gsettings set "$BINDING" name 'SpotLite'
  COMMAND="$DEST/spotlite-app --panel"
  [[ $DEST == *[!A-Za-z0-9_/.@+-]* ]] && COMMAND="'$DEST/spotlite-app' --panel"
  gsettings set "$BINDING" command "$COMMAND"
  # The keys only the first time: an update keeps the ones you chose since.
  [[ $NEW_BINDING ]] && gsettings set "$BINDING" binding '<Control><Shift>space'
  echo "shortcut: Ctrl+Shift+Space (Settings → Keyboard → Custom Shortcuts)"
else
  echo "shortcut: bind \`$DEST/spotlite-app --panel\` to a key in your desktop's keyboard settings"
fi

setsid "$DEST/spotlite-app" > /dev/null 2>&1 < /dev/null &
echo "SpotLite installed in $DEST and started (it lives in the tray). The first start downloads the model (~865 MB)."
