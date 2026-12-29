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

# The programs Spine runs come from /usr/bin only, so that is where they are
# looked for.
tools=${SPINE_TOOLS:-/usr/bin}

# Whether the desktop takes spine.desktop from this prefix.
entry_is_seen() {
    local dir dirs
    IFS=: read -ra dirs <<<"${XDG_DATA_HOME:-${HOME-}/.local/share}:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
    for dir in "${dirs[@]}"; do
        [[ ! -f $dir/applications/spine.desktop ]] || {
            [[ $dir/applications/spine.desktop -ef $desktop ]]
            return
        }
    done
    return 1
}

folders_default() {
    timeout 5 "$tools/xdg-mime" query default inode/directory 2>/dev/null || true
}

# Gives folders back to the program that had them, if Spine has them now. The
# menu entry and the program must still be there, or Spine is not reported.
give_folders_back() { # state folder
    local note=$1/folders-before before= dir dirs found=
    [[ -f $note && -x $tools/xdg-mime ]] && entry_is_seen || return 0
    [[ $(folders_default) == spine.desktop ]] || return 0
    read -r before <"$note" || true
    IFS=: read -ra dirs <<<"${XDG_DATA_HOME:-${HOME-}/.local/share}:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
    if [[ $before == *.desktop && $before != [-]* && $before != */* && $before != spine.desktop ]]; then
        for dir in "${dirs[@]}"; do
            # A "-" in the name may stand for a folder.
            [[ ! -f $dir/applications/$before && ! -f $dir/applications/${before/-//} ]] || found=1
        done
    fi
    if [[ -n $found ]]; then
        timeout 5 "$tools/xdg-mime" default "$before" inode/directory >/dev/null 2>&1 || true
        if [[ $(folders_default) == "$before" ]]; then
            printf 'Folders open in %s again.\n' "${before%.desktop}"
            return
        fi
    fi
    printf 'Spine opened your folders. Choose another program for them in the system settings.\n'
}

if [[ -n $remove ]]; then
    # The folder Spine itself uses: XDG_STATE_HOME if it is a full path.
    state=${XDG_STATE_HOME-}
    [[ $state == /* ]] || state=${HOME:-~}/.local/state
    give_folders_back "$state/spine"
    # spine.previous is the program an update has kept.
    rm -f -- "$binary" "$binary.previous" "$desktop" "$icon"
    refresh_icons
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

# The program path as an argument of an Exec line. It is quoted only if it has
# to be: xdg-mime does not take the quotes off, and so would not see Spine. A
# quoted one is escaped once more, as every value in a desktop file is.
backslash='\'
exec_path=$binary
reserved='[[:space:]"'"'"'\\><~|&;$*?#()`]'
if [[ $exec_path =~ $reserved ]]; then
    for sign in "$backslash" '"' '`' '$'; do
        exec_path=${exec_path//"$sign"/"$backslash$sign"}
    done
    exec_path=\"${exec_path//"$backslash"/"$backslash$backslash"}\"
fi

# No MimeType line is written, so that installing never makes Spine the program
# folders open in. The button in Settings adds it, and one that is there stays.
kinds=
if [[ -f $desktop ]]; then
    while IFS= read -r line || [[ -n $line ]]; do
        [[ $line != MimeType=* ]] || kinds=$line
    done <"$desktop"
fi

entry() {
    local line
    while IFS= read -r line; do
        if [[ $line == Exec=* ]]; then
            printf 'Exec=%s %%U\n' "$exec_path"
            [[ -z $kinds ]] || printf '%s\n' "$kinds"
        else
            printf '%s\n' "$line"
        fi
    done <"$from_desktop"
}

put 755 "$from_binary" "$binary"
put 644 "$from_icon" "$icon"
put 644 <(entry) "$desktop"
refresh_icons

printf 'Installed Spine in %s\n' "${prefix:-/}"

need() { # name, what does not work without it
    [[ -x $tools/$1 ]] || printf '%s is missing: %s.\n' "$1" "$2"
}
need bwrap 'no PDF, video, archive or sound previews, because Spine only runs those tools inside it'
need pdftoppm 'no PDF previews (package poppler or poppler-utils)'
need ffmpeg 'no video previews, and no title, artist or cover of sound files'
need bsdtar 'no list of what is in an archive (package libarchive or libarchive-tools)'
