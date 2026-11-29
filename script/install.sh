#!/usr/bin/env sh
set -eu

if [ "$(uname -s)" != Linux ] || [ "$#" -gt 1 ]; then
    echo "Usage on Linux: $0 [build-output-directory]" >&2
    exit 1
fi

repo_dir=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
build_dir=${1:-"${CARGO_TARGET_DIR:-"$repo_dir/target"}/release-fast"}
channel=${ZEB_CHANNEL:-$(cat "$repo_dir/crates/zed/RELEASE_CHANNEL")}
app_id=io.github.Addonay.Zeb
case "$channel" in
    stable) ;;
    dev) app_id=$app_id-Dev ;;
    nightly) app_id=$app_id-Nightly ;;
    preview) app_id=$app_id-Preview ;;
    *) echo "Unknown Zeb build channel: $channel" >&2; exit 1 ;;
esac

if [ ! -x "$build_dir/zeb" ] || [ ! -x "$build_dir/zeb-cli" ]; then
    echo "Expected zeb and zeb-cli in $build_dir." >&2
    echo "Build them with: cargo build --profile release-fast -p zed -p cli" >&2
    exit 1
fi

if command -v llvm-strip >/dev/null 2>&1; then
    strip_tool=llvm-strip
else
    strip_tool=strip
fi

app_dir=$HOME/.local/zeb.app
bin_dir=$HOME/.local/bin
desktop_dir=${XDG_DATA_HOME:-"$HOME/.local/share"}/applications

mkdir -p "$bin_dir" "$desktop_dir"
exec 9>"$HOME/.local/.zeb-install.lock"
flock 9
if [ -n "${ZEB_UPDATE_FROM:-}" ]; then
    if [ ! -f "$app_dir/share/zeb-version" ] ||
        [ "$(cat "$app_dir/share/zeb-version")" != "$ZEB_UPDATE_FROM" ]; then
        echo "Zeb changed since this update was offered. Restart and check again." >&2
        exit 1
    fi
fi
staging_dir=$(mktemp -d "$HOME/.local/.zeb-install.XXXXXX")
trap 'rm -rf -- "$staging_dir"' EXIT
trap 'exit 1' HUP INT TERM

mkdir -p "$staging_dir/app/bin" "$staging_dir/app/libexec" "$staging_dir/app/share"
install -m 755 "$build_dir/zeb" "$staging_dir/app/libexec/zeb-editor"
install -m 755 "$build_dir/zeb-cli" "$staging_dir/app/bin/zeb"
"$strip_tool" --strip-unneeded "$staging_dir/app/libexec/zeb-editor" "$staging_dir/app/bin/zeb"
icon=$repo_dir/crates/zed/resources/app-icon.png
if [ "$channel" != stable ]; then
    icon=$repo_dir/crates/zed/resources/app-icon-$channel.png
fi
install -m 644 "$icon" "$staging_dir/app/share/zeb.png"
if [ -f "$repo_dir/VERSION" ]; then
    install -m 644 "$repo_dir/VERSION" "$staging_dir/app/share/zeb-version"
fi

desktop_path_from_stdin() {
    sed 's/\\/\\\\/g'
}

ZEB_DESKTOP_EXEC=$(printf '%s' "$app_dir/bin/zeb" | sed 's/[%"\`$\\]/\\&/g; s/\\%/%%/g' | desktop_path_from_stdin)
ZEB_DESKTOP_ICON=$(printf '%s' "$app_dir/share/zeb.png" | desktop_path_from_stdin)
export ZEB_DESKTOP_EXEC ZEB_DESKTOP_ICON
awk -v app_id="$app_id" '
    { gsub(/\$APP_NAME/, "Zeb"); gsub(/\$DO_STARTUP_NOTIFY/, "true"); gsub(/\$APP_ARGS/, "%U") }
    /^TryExec=/ { $0 = "StartupWMClass=" app_id }
    /^Exec=/ {
        sub(/^Exec=\$APP_CLI/, "")
        $0 = "Exec=\"" ENVIRON["ZEB_DESKTOP_EXEC"] "\"" $0
    }
    /^Icon=/ { $0 = "Icon=" ENVIRON["ZEB_DESKTOP_ICON"] }
    { print }
' "$repo_dir/crates/zed/resources/zed.desktop.in" > "$staging_dir/$app_id.desktop"

if [ -e "$app_dir" ]; then
    mv -T -- "$app_dir" "$staging_dir/previous"
fi
if ! mv -T -- "$staging_dir/app" "$app_dir"; then
    if [ -e "$staging_dir/previous" ]; then
        mv -T -- "$staging_dir/previous" "$app_dir"
    fi
    exit 1
fi

ln -sfnT -- "$app_dir/bin/zeb" "$bin_dir/zeb"
install -m 644 "$staging_dir/$app_id.desktop" "$desktop_dir/$app_id.desktop"
for id in io.github.Addonay.Zeb io.github.Addonay.Zeb-Dev io.github.Addonay.Zeb-Nightly io.github.Addonay.Zeb-Preview; do
    if [ "$id" != "$app_id" ]; then
        rm -f -- "$desktop_dir/$id.desktop"
    fi
done
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$desktop_dir"
fi

echo "Installed Zeb. Run $bin_dir/zeb"
