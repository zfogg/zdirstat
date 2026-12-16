#!/bin/sh
# Isolated systemd-manager simulation; does not create an OS service.
set -eu
[ "$(id -u)" -ne 0 ] || { echo 'SKIP: run as an unprivileged user'; exit 0; }
repo=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/zdirstat-missing-test.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
export HOME="$tmp/home" XDG_CONFIG_HOME="$tmp/home/.config" XDG_DATA_HOME="$tmp/home/.local/share" XDG_STATE_HOME="$tmp/home/.local/state"
export PATH="$tmp/bin:$PATH" CALLS="$tmp/calls"
mkdir -p "$tmp/bin" "$XDG_CONFIG_HOME/systemd/user" "$XDG_CONFIG_HOME/zdirstat/fixture" "$XDG_STATE_HOME/zdirstat/fixture"
printf '#!/bin/sh\nprintf "Linux\\n"\n' > "$tmp/bin/uname"
printf '#!/bin/sh\nprintf "%%s\\n" "$*" >> "$CALLS"\n' > "$tmp/bin/systemctl"
printf '#!/bin/sh\n[ "$1" = daemon ] && [ "$2" = stopped ]\n' > "$tmp/control"
chmod +x "$tmp/bin/uname" "$tmp/bin/systemctl" "$tmp/control"
printf 'test definition\n' > "$XDG_CONFIG_HOME/systemd/user/fixture.service"
printf 'retained\n' > "$XDG_CONFIG_HOME/zdirstat/fixture/config.toml"
printf 'retained\n' > "$XDG_STATE_HOME/zdirstat/fixture/index.sqlite3"
if sh "$repo/scripts/service.sh" --start --scope=user --name=fixture --control-binary="$tmp/control" >"$tmp/start.out" 2>"$tmp/start.err"; then
    echo 'start unexpectedly accepted a missing executable' >&2; exit 1
fi
grep -q 'Installed executable is missing' "$tmp/start.err"
if sh "$repo/scripts/service.sh" --stop --scope=user --name=fixture >"$tmp/no-control.out" 2>"$tmp/no-control.err"; then
    echo 'stop unexpectedly skipped the writer-lease check' >&2; exit 1
fi
[ ! -e "$CALLS" ] || { echo 'manager was touched before control preflight' >&2; exit 1; }
sh "$repo/scripts/service.sh" --install=user --name=fixture --binary="$tmp/control"
installed="$XDG_DATA_HOME/zdirstat/fixture/bin/zdirstat"
[ -x "$installed" ] || { echo 'reinstall did not restore the executable' >&2; exit 1; }
[ "$(cat "$XDG_CONFIG_HOME/zdirstat/fixture/config.toml")" = retained ]
[ "$(cat "$XDG_STATE_HOME/zdirstat/fixture/index.sqlite3")" = retained ]
mv -- "$installed" "$installed.test-held"
sh "$repo/scripts/service.sh" --stop --scope=user --name=fixture --control-binary="$tmp/control"
sh "$repo/scripts/service.sh" --remove --scope=user --name=fixture --control-binary="$tmp/control"
[ ! -e "$XDG_CONFIG_HOME/systemd/user/fixture.service" ]
[ -f "$XDG_CONFIG_HOME/zdirstat/fixture/config.toml" ]
[ -f "$XDG_STATE_HOME/zdirstat/fixture/index.sqlite3" ]
grep -q -- '--user stop fixture.service' "$CALLS"
grep -q -- '--user disable fixture.service' "$CALLS"
echo 'PASS: missing binary retains lease preflight and permits reinstall, stop and removal'
