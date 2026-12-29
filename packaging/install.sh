#!/usr/bin/env bash
# Installs, updates or removes Spine for one user. Downloads nothing.
set -euo pipefail

usage='usage: install.sh [--prefix DIR] [--remove]'

fail() {
    printf 'install.sh: %s\n' "$1" >&2
    exit "${2:-1}"
}

prefix=
remove=
while (($#)); do
    case $1 in
        --prefix)
            [[ -n ${2-} && $2 != --* ]] || fail "$usage" 2
            prefix=$2
            shift
            ;;
        --remove) remove=1 ;;
        -h | --help)
            printf '%s\n' "$usage"
            exit 0
            ;;
        *) fail "$usage" 2 ;;
    esac
    shift
done

if [[ -z $prefix ]]; then
    [[ $(id -u) != 0 ]] || fail 'not run as root: it installs for one user. To install elsewhere, give --prefix DIR.'
    [[ -n ${HOME-} ]] || fail 'HOME is not set; give --prefix DIR.'
    prefix=$HOME/.local
fi
# The desktop file needs the full path.
[[ $prefix == /* ]] || prefix=$PWD/$prefix
while [[ $prefix == */ ]]; do prefix=${prefix%/}; done

binary=$prefix/bin/spine
desktop=$prefix/share/applications/spine.desktop
icon=$prefix/share/icons/hicolor/scalable/apps/spine.svg

# GTK believes an icon cache that is not older than its folder, even if it does
# not list the icon. A cache that is there is refreshed, or else made older than
# the folder. None is created, and nothing here stops the script.
refresh_icons() {
    local icons=$prefix/share/icons/hicolor tool
    [[ -f $icons/icon-theme.cache ]] || return 0
    for tool in gtk-update-icon-cache gtk4-update-icon-cache; do
        ! "$tool" -q -f -t "$icons" >/dev/null 2>&1 || return 0
    done
    touch -- "$icons" 2>/dev/null || true
}

if [[ -n $remove ]]; then
    # spine.previous is the program an update has kept.
    rm -f -- "$binary" "$binary.previous" "$desktop" "$icon"
    refresh_icons
    # The folder Spine itself uses: XDG_STATE_HOME if it is a full path.
    state=${XDG_STATE_HOME-}
    [[ $state == /* ]] || state=${HOME:-~}/.local/state
    printf 'Removed Spine from %s\n' "${prefix:-/}"
    printf 'Settings, journals and logs in %s stay.\n' "$state/spine"
    exit 0
fi

# The specification forbids "=", and GLib does not find a program with "%" in its path.
[[ $prefix != *[=%[:cntrl:]]* ]] ||
    fail 'a menu entry cannot start a program with "=", "%" or a control character in its path; give another --prefix DIR.'

# A release archive has everything beside this script, the source tree does not.
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
first_of() {
    local file
    for file; do
        if [[ -f $file ]]; then
            printf '%s\n' "$file"
            return
        fi
    done
    return 1
}
from_binary=$(first_of "$here/spine" "$here/../target/release/spine") ||
    fail 'no spine binary here; build it first with: cargo build --release'
from_desktop=$(first_of "$here/spine.desktop") || fail "spine.desktop is missing beside $here/install.sh"
from_icon=$(first_of "$here/spine.svg" "$here/../assets/brand/spine.svg") || fail 'the icon spine.svg is missing'

temporary=
trap '[[ -z $temporary ]] || rm -f -- "$temporary"' EXIT

# Writes a file beside its place and renames it over the old one, so that a
# running Spine keeps the file it was started from.
put() { # mode from to
    mkdir -p -- "${3%/*}"
    temporary=$(mktemp -- "${3%/*}/.spine.XXXXXX")
    cat -- "$2" >"$temporary"
    chmod "$1" -- "$temporary"
    mv -fT -- "$temporary" "$3"
    temporary=
}

# The program path as a quoted argument of an Exec line, which is then escaped
# once more as every value in a desktop file is.
backslash='\'
exec_path=$binary
for sign in "$backslash" '"' '`' '$'; do
    exec_path=${exec_path//"$sign"/"$backslash$sign"}
done
exec_path=${exec_path//"$backslash"/"$backslash$backslash"}

entry() {
    local line
    while IFS= read -r line; do
        [[ $line != Exec=* ]] || line="Exec=\"$exec_path\""
        printf '%s\n' "$line"
    done <"$from_desktop"
}

put 755 "$from_binary" "$binary"
put 644 "$from_icon" "$icon"
put 644 <(entry) "$desktop"
refresh_icons

printf 'Installed Spine in %s\n' "${prefix:-/}"

# Spine runs these from /usr/bin only, so that is where they are looked for.
tools=${SPINE_TOOLS:-/usr/bin}
need() { # name, what does not work without it
    [[ -x $tools/$1 ]] || printf '%s is missing: %s.\n' "$1" "$2"
}
need bwrap 'no PDF, video, archive or sound previews, because Spine only runs those tools inside it'
need pdftoppm 'no PDF previews (package poppler or poppler-utils)'
need ffmpeg 'no video previews, and no title, artist or cover of sound files'
need bsdtar 'no list of what is in an archive (package libarchive or libarchive-tools)'
