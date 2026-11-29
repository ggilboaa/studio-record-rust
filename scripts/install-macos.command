#!/bin/sh
# Run from the extracted distribution folder.
set -eu
app="$(dirname "$0")/Studio Record.app"
if [ ! -d "$app" ]; then
  printf '%s\n' 'Extract Studio Record.app and this installer into the same folder, then run the installer again.'
  exit 1
fi
/usr/bin/codesign --verify --deep --strict "$app"

destination="$HOME/Applications/Studio Record.app"
if [ -e "$destination" ]; then
  printf '%s' 'Replace Studio Record in your personal Applications folder? [y/N] '
  read -r answer
  case "$answer" in y|Y|yes|YES) ;; *) exit 0 ;; esac
fi

if [ ! -d /Library/Audio/Plug-Ins/HAL/BlackHole2ch.driver ]; then
  printf '%s' 'Install BlackHole 2ch for the virtual microphone? [y/N] '
  read -r answer
  case "$answer" in
    y|Y|yes|YES)
      brew="$(command -v brew || true)"
      if [ -z "$brew" ]; then
        for candidate in /opt/homebrew/bin/brew /usr/local/bin/brew; do
          if [ -x "$candidate" ]; then brew="$candidate"; break; fi
        done
      fi
      if [ -n "$brew" ]; then
        if "$brew" install --cask blackhole-2ch; then
          printf '%s\n' 'Restart macOS after installation so BlackHole becomes available.'
        else
          printf '%s\n' 'Homebrew could not install BlackHole. Opening the official installer page.'
          /usr/bin/open https://existential.audio/blackhole/
        fi
      else
        printf '%s\n' 'Opening the official BlackHole installer page. Install the 2-channel driver.'
        /usr/bin/open https://existential.audio/blackhole/
      fi
      ;;
  esac
fi
mkdir -p "$HOME/Applications"
staging="$(mktemp -d "$HOME/Applications/.studio-record.XXXXXX")"
trap 'rm -rf "$staging"' EXIT
/usr/bin/ditto "$app" "$staging/Studio Record.app"
/usr/bin/codesign --verify --deep --strict "$staging/Studio Record.app"
if [ -e "$destination" ]; then
  previous="$HOME/Applications/Studio Record (previous $(date +%Y%m%d-%H%M%S)).app"
  mv "$destination" "$previous"
fi
if ! mv "$staging/Studio Record.app" "$destination"; then
  if [ "${previous:-}" ] && [ ! -e "$destination" ]; then mv "$previous" "$destination"; fi
  exit 1
fi
printf 'Installed at %s\n' "$destination"
