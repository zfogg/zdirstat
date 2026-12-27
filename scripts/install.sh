#!/bin/sh
set -eu

script_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
repo_root=$(cd -- "$script_dir/.." && pwd -P)

usage() {
    cat <<'EOF'
Usage: install.sh [--prefix=DIR] [--destdir=DIR] [--binary=PATH]
                  [--service=system|user] [--name=NAME] [--run-as=USER]
                  [--config=PATH] [--no-start]
       install.sh --uninstall [--prefix=DIR] [--destdir=DIR]
                  [--service=system|user] [--name=NAME]

Installs the zdirstat binary into <PREFIX>/bin/zdirstat and, on Linux, installs
reference systemd unit files into <PREFIX>/lib/systemd/{system,user}/.

Options:
  --prefix=DIR, --prefix DIR    Install prefix (env: PREFIX, default: /usr/local)
  --destdir=DIR, --destdir DIR  Staging root prepended to PREFIX (env: DESTDIR)
  --binary=PATH, --binary PATH  Built zdirstat executable
                                (default: target/release/zdirstat)
  --service=system|user         Also install/start (or remove) the managed service
  --name=NAME                   Managed service instance name (default: zdirstat)
  --run-as=USER                 System service user passed to service.sh
  --config=PATH                 Seed TOML config passed to service.sh
  --no-start                    Install service without starting it
  --uninstall                   Remove installed binary and reference unit files
  -h, --help                    Show this help
EOF
}

die() { printf '%s\n' "$*" >&2; exit 1; }

require_value() {
    [ "$#" -ge 2 ] && [ -n "$2" ] || die "Option $1 requires a value. See --help."
}

prefix=${PREFIX:-/usr/local}
destdir=${DESTDIR:-}
binary=
service_scope=
name=zdirstat
run_as=
source_config=
start_service=1
uninstall=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        -h|--help) usage; exit 0 ;;
        --uninstall) uninstall=1; shift ;;
        --prefix=*) prefix=${1#*=}; shift ;;
        --prefix) require_value "$@"; prefix=$2; shift 2 ;;
        --destdir=*) destdir=${1#*=}; shift ;;
        --destdir) require_value "$@"; destdir=$2; shift 2 ;;
        --binary=*) binary=${1#*=}; shift ;;
        --binary) require_value "$@"; binary=$2; shift 2 ;;
        --service=*) service_scope=${1#*=}; shift ;;
        --service) require_value "$@"; service_scope=$2; shift 2 ;;
        --name=*) name=${1#*=}; shift ;;
        --name) require_value "$@"; name=$2; shift 2 ;;
        --run-as=*) run_as=${1#*=}; shift ;;
        --run-as) require_value "$@"; run_as=$2; shift 2 ;;
        --config=*) source_config=${1#*=}; shift ;;
        --config) require_value "$@"; source_config=$2; shift 2 ;;
        --no-start) start_service=0; shift ;;
        --start) start_service=1; shift ;;
        *) die "Unknown option: $1. See --help." ;;
    esac
done

case "$prefix" in
    /*) ;;
    *) die "PREFIX must be an absolute path: $prefix" ;;
esac
case "$prefix" in
    *[[:cntrl:]]*) die "PREFIX cannot contain control characters." ;;
esac
if [ -n "$destdir" ]; then
    case "$destdir" in
        *[[:cntrl:]]*) die "DESTDIR cannot contain control characters." ;;
    esac
fi
if [ -n "$service_scope" ]; then
    case "$service_scope" in
        system|user) ;;
        *) die "Invalid --service scope: $service_scope (expected system or user)" ;;
    esac
fi

prefix_clean=${prefix%/}
destdir_clean=${destdir%/}
install_root="${destdir_clean}${prefix_clean}"
bindir="${install_root}/bin"
systemd_system_dir="${install_root}/lib/systemd/system"
systemd_user_dir="${install_root}/lib/systemd/user"
target_binary="${bindir}/zdirstat"
target_system_unit="${systemd_system_dir}/zdirstat.service"
target_user_unit="${systemd_user_dir}/zdirstat.service"

if [ "$uninstall" -eq 1 ]; then
    if [ -n "$service_scope" ]; then
        [ -z "$destdir" ] || die "--service cannot be combined with DESTDIR."
        set -- "$script_dir/service.sh" --remove --scope="$service_scope" --name="$name" --prefix="$prefix"
        if [ -x "$target_binary" ]; then
            set -- "$@" --control-binary="$target_binary"
        fi
        sh "$@"
    fi
    removed=0
    for path in "$target_binary" "$target_system_unit" "$target_user_unit"; do
        if [ -e "$path" ] || [ -L "$path" ]; then
            rm -f -- "$path"
            printf 'Removed %s\n' "$path"
            removed=1
        fi
    done
    for dir in "$systemd_system_dir" "$systemd_user_dir" "${install_root}/lib/systemd"; do
        if [ -d "$dir" ]; then
            rmdir "$dir" 2>/dev/null || true
        fi
    done
    if [ "$removed" -eq 0 ]; then
        printf 'Nothing to remove under %s\n' "${install_root:-/}"
    else
        printf 'Uninstall complete. Service configuration and index data were preserved.\n'
    fi
    exit 0
fi

if [ -z "$binary" ]; then
    binary="$repo_root/target/release/zdirstat"
fi
case "$binary" in
    /*) ;;
    *) binary="$(pwd -P)/$binary" ;;
esac
[ -f "$binary" ] && [ -x "$binary" ] ||
    die "Built executable not found: $binary. Run 'make build DEBUG=0' first or pass --binary=PATH."

umask 022
mkdir -p "$bindir"
tmp=$(mktemp "$bindir/.zdirstat.XXXXXXXX")
trap 'rm -f -- "$tmp"' EXIT
cp -- "$binary" "$tmp"
chmod 755 "$tmp"
mv -f -- "$tmp" "$target_binary"
trap - EXIT
printf 'Installed %s\n' "$target_binary"

if [ "$(uname -s)" = Linux ]; then
    src_system_unit="$repo_root/service/systemd/zdirstat.service"
    src_user_unit="$repo_root/service/systemd/zdirstat-user.service"
    if [ -f "$src_system_unit" ]; then
        mkdir -p "$systemd_system_dir"
        tmp=$(mktemp "$systemd_system_dir/.zdirstat.XXXXXXXX")
        trap 'rm -f -- "$tmp"' EXIT
        sed "s|/usr/local/lib/zdirstat|${prefix_clean}/lib/zdirstat|g" "$src_system_unit" > "$tmp"
        chmod 644 "$tmp"
        mv -f -- "$tmp" "$target_system_unit"
        trap - EXIT
        printf 'Installed %s\n' "$target_system_unit"
    fi
    if [ -f "$src_user_unit" ]; then
        mkdir -p "$systemd_user_dir"
        tmp=$(mktemp "$systemd_user_dir/.zdirstat.XXXXXXXX")
        trap 'rm -f -- "$tmp"' EXIT
        cp -- "$src_user_unit" "$tmp"
        chmod 644 "$tmp"
        mv -f -- "$tmp" "$target_user_unit"
        trap - EXIT
        printf 'Installed %s\n' "$target_user_unit"
    fi
fi

if [ -n "$service_scope" ]; then
    [ -z "$destdir" ] || die "--service cannot be combined with DESTDIR."
    set -- "$script_dir/service.sh" --install="$service_scope" --name="$name" --prefix="$prefix" --binary="$target_binary"
    if [ -n "$run_as" ]; then
        set -- "$@" --run-as="$run_as"
    fi
    if [ -n "$source_config" ]; then
        set -- "$@" --config="$source_config"
    fi
    sh "$@"
    if [ "$start_service" -eq 1 ]; then
        sh "$script_dir/service.sh" --start --scope="$service_scope" --name="$name" --prefix="$prefix"
    fi
fi
