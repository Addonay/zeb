#!/usr/bin/env sh
set -eu

if [ "$#" -ne 2 ]; then
    echo "Usage: $0 <build-output-directory> <output-tar.gz>" >&2
    exit 1
fi

repo_dir=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
build_dir=$1
archive=$2
channel=${ZED_RELEASE_CHANNEL:-$(cat "$repo_dir/crates/zed/RELEASE_CHANNEL")}
staging_dir=$(mktemp -d)
trap 'rm -rf -- "$staging_dir"' EXIT

resources=crates/zed/resources
mkdir -p "$staging_dir/build" "$staging_dir/script" "$staging_dir/$resources"
install -m 755 "$build_dir/zeb" "$build_dir/zeb-cli" "$staging_dir/build"
install -m 755 "$repo_dir/script/install.sh" "$repo_dir/script/uninstall.sh" "$staging_dir/script"
install -m 644 "$repo_dir/LICENSE-APACHE" "$repo_dir/LICENSE-GPL" "$staging_dir"
printf '%s\n' "$channel" > "$staging_dir/crates/zed/RELEASE_CHANNEL"
install -m 644 "$repo_dir/$resources/zed.desktop.in" "$repo_dir/$resources/app-icon.png" "$staging_dir/$resources"
if [ "$channel" != stable ]; then
    install -m 644 "$repo_dir/$resources/app-icon-$channel.png" "$staging_dir/$resources"
fi
sed -n 's/^version = "\([^"]*\)"$/\1/p' "$repo_dir/crates/zed/Cargo.toml" > "$staging_dir/VERSION"
test -s "$staging_dir/VERSION"
tar -czf "$archive" -C "$staging_dir" VERSION LICENSE-APACHE LICENSE-GPL script build crates
