#!/bin/sh
set -eu
bin_dir=$(cd "$(dirname "$0")" && pwd -P)
config="$bin_dir/../../../../../config.toml"
if [ ! -f "$config" ]; then
    config="$bin_dir/../../../config.toml"
fi
exec "$bin_dir/jetkvm-remote" --config "$config" "$@"
