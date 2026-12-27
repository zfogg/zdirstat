#!/bin/sh
set -eu

script_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
exec sh "$script_dir/install.sh" --uninstall "$@"
