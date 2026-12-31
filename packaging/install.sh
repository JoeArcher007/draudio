#!/bin/sh
# Installs Dr. Audiofile from this folder, or takes it away again.
#
#   ./install.sh [--prefix FOLDER]
#   ./install.sh --uninstall [--prefix FOLDER]
#
# FOLDER is /usr/local when run as root, and ~/.local otherwise. The program goes in FOLDER/bin,
# its man pages in FOLDER/share/man, completions for bash, zsh and fish where each shell looks, its
# menu entry, icon and AppStream metadata where desktops and software centres look, and its README and notices in FOLDER/share/doc/draudio, with a list of every file put in place,
# which --uninstall takes away and nothing else. Settings and run records in ~/.config/draudio and
# ~/.local/state/draudio are yours, and never touched.
#
# Dr. Audiofile runs rsgain 3.8, flac 1.5.0 and FFmpeg 9.0, or newer: install them from your
# system's packages. `draudio settings` says which it finds.

set -eu

here=$(cd "$(dirname "$0")" && pwd)
prefix=
remove=no
while [ $# -gt 0 ]; do
    case $1 in
        --prefix)
            [ $# -ge 2 ] || { echo "install.sh: --prefix needs a folder" >&2; exit 2; }
            prefix=$2
            shift 2
            ;;
        --prefix=*) prefix=${1#--prefix=}; shift ;;
        --uninstall) remove=yes; shift ;;
        -h | --help) sed -n '2,/^$/s/^# \{0,1\}//p' "$0"; exit 0 ;;
        *) echo "install.sh: no such option: $1 (try --help)" >&2; exit 2 ;;
    esac
done
if [ -z "$prefix" ]; then
    if [ "$(id -u)" = 0 ]; then prefix=/usr/local; else prefix=${HOME:?}/.local; fi
fi
case $prefix in
    /*) ;;
    *) prefix=$(pwd)/$prefix ;;
esac
docs=$prefix/share/doc/draudio
installed=$docs/installed-files
app=ca.ngwnn.DrAudiofile

# Each file here, and where it goes under the prefix.
places() {
    echo "draudio bin/draudio"
    for page in "$here"/man/*.1; do
        echo "man/${page##*/} share/man/man1/${page##*/}"
    done
    echo "completions/draudio.bash share/bash-completion/completions/draudio"
    echo "completions/_draudio share/zsh/site-functions/_draudio"
    echo "completions/draudio.fish share/fish/vendor_completions.d/draudio.fish"
    echo "desktop/$app.desktop share/applications/$app.desktop"
    echo "desktop/$app.metainfo.xml share/metainfo/$app.metainfo.xml"
    echo "desktop/$app.svg share/icons/hicolor/scalable/apps/$app.svg"
    echo "desktop/$app-symbolic.svg share/icons/hicolor/symbolic/apps/$app-symbolic.svg"
    echo "README.md share/doc/draudio/README.md"
    echo "LICENSE share/doc/draudio/LICENSE"
    for notice in "$here"/licences/*; do
        echo "licences/${notice##*/} share/doc/draudio/licences/${notice##*/}"
    done
}

# A desktop with an icon cache only looks past it once the theme's folder is newer than it is.
icons_changed() {
    touch -c -- "$prefix/share/icons/hicolor" 2> /dev/null || true
}

# The menu entry with the program's whole path, since a desktop's $PATH needn't have the prefix's
# bin. Quoted as the Desktop Entry spec has it: a backslash before a character that's special in
# quotes, every backslash doubled again since the value is a string, and a percent sign doubled.
# GLib looks for the program before it halves those, so a path with one is given to env to run.
# In the shell alone, since a small system may have no awk, and byte by byte, since a path needn't be
# text: in a subshell, so that only this is in the C locale.
menu_entry() (
    LC_ALL=C
    rest=$prefix/bin/draudio
    quoted=
    env=
    while [ -n "$rest" ]; do
        char=${rest%"${rest#?}"}
        rest=${rest#?}
        case $char in
            \\) quoted=$quoted'\\\\' ;;
            \" | \` | \$) quoted=$quoted'\\'$char ;;
            %) quoted=$quoted%% env='env ' ;;
            *) quoted=$quoted$char ;;
        esac
    done
    while IFS= read -r line; do
        [ "$line" != Exec=draudio ] || line="Exec=$env\"$quoted\""
        printf '%s\n' "$line"
    done < "$here/desktop/$app.desktop"
)

if [ "$remove" = yes ]; then
    if [ ! -f "$installed" ]; then
        echo "install.sh: Dr. Audiofile isn't installed in $prefix (no $installed)" >&2
        exit 1
    fi
    while IFS= read -r path; do
        case $path in
            "$prefix"/*) rm -f -- "$path" ;;
            *) echo "install.sh: not removing $path, which isn't in $prefix" >&2 ;;
        esac
    done < "$installed"
    rm -f -- "$installed"
    icons_changed
    rmdir -- "$docs/licences" "$docs" 2> /dev/null || true
    echo "Took Dr. Audiofile out of $prefix. Your settings and run records are still there."
    exit 0
fi

list=$(mktemp)
entry=$(mktemp)
trap 'rm -f -- "$list" "$entry"' EXIT
menu_entry > "$entry"
places | while read -r from to; do
    case $from in
        draudio) mode=755 ;;
        *) mode=644 ;;
    esac
    case $from in
        *.desktop) source=$entry ;;
        *) source=$here/$from ;;
    esac
    install -D -m "$mode" -- "$source" "$prefix/$to"
    echo "$prefix/$to" >> "$list"
done
install -D -m 644 -- "$list" "$installed"
icons_changed
echo "Installed Dr. Audiofile $("$prefix/bin/draudio" --version | cut -d' ' -f2) in $prefix"

case :${PATH:-}: in
    *:"$prefix/bin":*) ;;
    *) echo "NOTE: $prefix/bin isn't on your PATH, so add it to run draudio by name" ;;
esac
if [ "$(id -u)" != 0 ]; then
    echo "NOTE: zsh looks for completions in its fpath, which needs $prefix/share/zsh/site-functions added"
fi
echo "It needs rsgain 3.8, flac 1.5.0 and FFmpeg 9.0, or newer. \`draudio settings\` says which it finds."
