#!/usr/bin/env sh
set -eu

if [ "$(uname -s)" != Linux ]; then
    echo "The Zeb installer supports Linux." >&2
    exit 1
fi

desktop_dir=${XDG_DATA_HOME:-"$HOME/.local/share"}/applications
mkdir -p "$HOME/.local"
exec 9>"$HOME/.local/.zeb-install.lock"
flock 9
rm -rf -- "$HOME/.local/zeb.app"
rm -f -- "$HOME/.local/bin/zeb"
for id in io.github.Addonay.Zeb io.github.Addonay.Zeb-Dev io.github.Addonay.Zeb-Nightly io.github.Addonay.Zeb-Preview; do
    rm -f -- "$desktop_dir/$id.desktop"
done
if [ -d "$desktop_dir" ] && command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$desktop_dir"
fi

echo "Uninstalled Zeb. Your settings and data are still available."
