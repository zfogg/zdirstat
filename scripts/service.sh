#!/bin/sh
set -eu

usage() {
    cat <<'EOF'
Usage: service.sh --install=system|user [--binary=PATH] [--config=PATH] [--run-as=USER] [--prefix=DIR]
       service.sh --start|--stop|--restart|--status|--remove [--scope=system|user] [--prefix=DIR] [--control-binary=PATH]
       service.sh --install=system|user --stage=DIR [install options]

Lifecycle operations default to user scope. Use --name=NAME for separate instances
(default: zdirstat). Install copies the binary and seeds an editable config.
--prefix (or PREFIX env var) sets the Linux system install prefix (default: /usr/local).
--stage writes an inspectable definition without registering it or requiring root.
--remove unregisters the service and preserves its config and index.
--control-binary supplies zdirstat for the lease check if the installed binary is missing.
EOF
}

die() { printf '%s\n' "$*" >&2; exit 1; }
set_action() {
    [ -z "$action" ] || die "Choose one lifecycle operation. See --help."
    action=$1
}

action= scope= install_scope= binary= control_binary= source_config= stage= run_as= name=zdirstat
prefix=${PREFIX:-/usr/local}
validate_config= check_root= check_method= check_port=
for arg in "$@"; do
    case "$arg" in
        --help|-h) usage; exit 0 ;;
        --install=*) set_action install; install_scope=${arg#*=} ;;
        --start|--stop|--restart|--status|--remove) set_action "${arg#--}" ;;
        --scope=*) scope=${arg#*=} ;;
        --name=*) name=${arg#*=} ;;
        --prefix=*) prefix=${arg#*=} ;;
        --binary=*) binary=${arg#*=} ;;
        --control-binary=*) control_binary=${arg#*=} ;;
        --config=*) source_config=${arg#*=} ;;
        --validate-config) validate_config=1 ;;
        --check-root) check_root=1 ;;
        --check-method) check_method=1 ;;
        --check-port) check_port=1 ;;
        --stage=*) stage=${arg#*=} ;;
        --run-as=*) run_as=${arg#*=} ;;
        *) die "Unknown option: $arg. See --help." ;;
    esac
done
[ -n "$action" ] || { usage >&2; exit 2; }
case "$name" in ''|*[!a-z0-9-]*|-*|*-) die "Invalid instance name: $name" ;; esac
[ "${#name}" -le 40 ] || die "Instance names can contain at most 40 characters."
if [ "$action" = install ]; then
    [ -z "$scope" ] || [ "$scope" = "$install_scope" ] || die "--scope disagrees with --install."
    scope=$install_scope
    [ -n "$scope" ] || die "Choose --install=user or --install=system."
else
    [ -z "$binary$source_config$stage$run_as$validate_config$check_root$check_method$check_port" ] || die "Install options require --install."
    scope=${scope:-user}
fi
case "$scope" in system|user) ;; *) die "Invalid service scope: $scope" ;; esac
[ -z "$check_root$check_method$check_port" ] || [ -n "$validate_config" ] || die "Config checks require --validate-config."
[ -z "$validate_config" ] || [ -n "$source_config" ] || die "Config validation requires --config."
uid=$(id -u)
if [ "$scope" = user ]; then
    [ -z "$run_as" ] || die "--run-as applies to system installations."
    [ "$uid" -ne 0 ] || [ -n "$stage" ] || die "Run user lifecycle operations from the intended user account."
    identity=$(id -un)
else
    if [ -z "$stage" ] && [ "$uid" -ne 0 ] && [ "$action" != status ]; then
        self=$(cd -- "$(dirname -- "$0")" && pwd -P)/$(basename -- "$0")
        die "System scope requires elevation. Rerun your command with sudo, for example: sudo \"$self\" --install=system"
    fi
    identity=${run_as:-nobody}
    case "$identity" in ''|*[!a-zA-Z0-9_.-]*|-*) die "Invalid service identity: $identity" ;; esac
    if [ "$action" = install ] && [ -z "$stage" ]; then
        group=$(id -gn "$identity") || die "Create the service account or choose an existing account with --run-as."
    fi
fi

case "$(uname -s)" in
    Linux)
        backend=systemd
        unit=$name.service
        if [ "$scope" = system ]; then
            [ -n "$prefix" ] || die "Prefix cannot be empty."
            prefix=${prefix%/}
            program=$prefix/lib/zdirstat/$name
            config_dir=/etc/zdirstat/$name
            data=/var/lib/zdirstat/$name
            definition=/etc/systemd/system/$unit
        else
            # The XDG base-directory specification requires absolute paths;
            # ignore relative values and use the corresponding home default.
            case ${XDG_DATA_HOME:-} in /*) data_home=$XDG_DATA_HOME ;; *) data_home=$HOME/.local/share ;; esac
            case ${XDG_CONFIG_HOME:-} in /*) config_home=$XDG_CONFIG_HOME ;; *) config_home=$HOME/.config ;; esac
            case ${XDG_STATE_HOME:-} in /*) state_home=$XDG_STATE_HOME ;; *) state_home=$HOME/.local/state ;; esac
            program=$data_home/zdirstat/$name/bin
            config_dir=$config_home/zdirstat/$name
            data=$state_home/zdirstat/$name
            definition=$config_home/systemd/user/$unit
        fi
        journal_scope=; [ "$scope" = system ] || journal_scope="--user "
        logs="$data/logs/service.<pid>.log (or journalctl ${journal_scope}-u $unit)"
        ;;
    Darwin)
        backend=launchctl
        if [ "$name" = zdirstat ]; then
            label=gg.zfo.zdirstat
        else
            label=gg.zfo.zdirstat.$name
        fi
        if [ "$scope" = system ]; then
            program="/Library/Application Support/zdirstat/system/$name/bin"
            config_dir="/Library/Application Support/zdirstat/system/$name/config"
            data="/Library/Application Support/zdirstat/system/$name/state"
            definition=/Library/LaunchDaemons/$label.plist
            domain=system
        else
            program="$HOME/Library/Application Support/zdirstat/$name/bin"
            config_dir="$HOME/Library/Application Support/zdirstat/$name/config"
            data="$HOME/Library/Application Support/zdirstat/$name/state"
            definition="$HOME/Library/LaunchAgents/$label.plist"
            domain=gui/$uid
            session_type=Aqua
            if [ -z "$stage" ]; then
                gui_loaded= user_loaded=
                launchctl print "gui/$uid/$label" >/dev/null 2>&1 && gui_loaded=1
                launchctl print "user/$uid/$label" >/dev/null 2>&1 && user_loaded=1
                [ -z "$gui_loaded" ] || [ -z "$user_loaded" ] ||
                    die "The user service is loaded in both gui/$uid and user/$uid. Remove the duplicate before continuing."
                if [ -n "$user_loaded" ]; then
                    domain=user/$uid; session_type=Background
                elif [ -n "$gui_loaded" ]; then
                    domain=gui/$uid
                elif [ -f "$definition" ]; then
                    # Preserve a previously installed job's session type.
                    if [ -x /usr/libexec/PlistBuddy ] &&
                        [ "$(/usr/libexec/PlistBuddy -c 'Print :LimitLoadToSessionType' "$definition" 2>/dev/null || :)" = Background ]; then
                        domain=user/$uid; session_type=Background
                    fi
                elif launchctl print "user/$uid" >/dev/null 2>&1; then
                    domain=user/$uid; session_type=Background
                fi
            fi
        fi
        logs="$data/logs/service.<pid>.log"
        ;;
    *) die "Supported service managers are systemd and launchctl. Use service.ps1 on Windows." ;;
esac

absolute() {
    case "$1" in /*) ;; *) die "Expected an absolute path: $1" ;; esac
    case "$1" in *[[:cntrl:]]*) die 'Service paths cannot contain control characters.' ;; esac
}
if [ -n "$stage" ]; then
    absolute "$stage"
    program="$stage/bin"
    config_dir="$stage/config"
    data="$stage/state"
    definition="$stage/$(basename -- "$definition")"
    logs="$data/logs/service.<pid>.log"
fi
config=$config_dir/config.toml
executable=$program/zdirstat
for path in "$program" "$config_dir" "$data" "$definition"; do absolute "$path"; done
[ -z "$control_binary" ] || absolute "$control_binary"

if [ "$action" = install ] || [ "$action" = status ]; then
    printf 'Backend %s | scope %s | instance %s\nDefinition %s\nConfig %s\nData %s\nLogs %s\n' \
        "$backend" "$scope" "$name" "$definition" "$config" "$data" "$logs"
    if [ "$backend" = launchctl ]; then printf 'Domain %s\n' "$domain"; fi
fi

# Check the selected launchd domain before copying or writing configuration.
# Staged definitions remain inspectable without a running launchd session.
if [ "$backend" = launchctl ] && [ "$scope" = user ] && [ -z "$stage" ]; then
    case "$action" in
        install|start|stop|restart)
            launchctl print "$domain" >/dev/null 2>&1 ||
                die "The macOS user service needs an accessible $domain launchd domain for $identity. Sign in to that user session and rerun this command, or use a system service with sudo."
            ;;
    esac
fi

systemctl_for_scope() {
    if [ "$scope" = user ]; then
        systemctl --user "$@"
    else
        systemctl "$@"
    fi
}

systemd_path() { printf '%s' "$1" | sed 's/%/%%/g'; }
systemd_quote() { printf '"%s"' "$(systemd_path "$1" | sed 's/[\\"]/\\&/g')"; }
xml() { printf '%s' "$1" | sed 's/\&/\&amp;/g; s/</\&lt;/g; s/>/\&gt;/g'; }
xml_string() { printf '<string>%s</string>\n' "$(xml "$1")"; }

write_definition() {
    set -- "$executable" service --service-manager "$backend" --service-scope "$scope" \
        --service-name "$name" --config "$config" --data-dir "$data" --log-dir "$data/logs"
    if [ "$backend" = systemd ]; then
        printf '[Unit]\nDescription=zdirstat index service (%s)\nAfter=local-fs.target\n\n' "$name"
        printf '[Service]\nType=exec\n'
        if [ "$scope" = system ]; then
            printf 'User=%s\n' "$identity"
        fi
        printf 'CPUQuota=20%%\nCPUWeight=10\nIOWeight=10\n'
        printf 'WorkingDirectory=%s\nExecStart=:' "$(systemd_path "$data")"
        for argument in "$@"; do systemd_quote "$argument"; printf ' '; done
        printf '\nRestart=on-failure\nRestartSec=3s\nTimeoutStopSec=45s\nNice=19\nCPUSchedulingPolicy=idle\nIOSchedulingClass=idle\nNoNewPrivileges=yes\nUMask=0077\n'
        if [ "$scope" = system ]; then
            printf '\n[Install]\nWantedBy=multi-user.target\n'
        else
            printf '\n[Install]\nWantedBy=default.target\n'
        fi
    else
        cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>$label</string>
<key>RunAtLoad</key><true/>
<key>LowPriorityIO</key><true/>
<key>Nice</key><integer>10</integer>
<key>Umask</key><integer>63</integer>
<key>ExitTimeOut</key><integer>45</integer>
EOF
        if [ "$scope" = system ]; then printf '<key>UserName</key>'; xml_string "$identity"; fi
        if [ "$scope" = user ] && [ "$session_type" = Background ]; then
            printf '<key>LimitLoadToSessionType</key>'; xml_string Background
        fi
        printf '<key>WorkingDirectory</key>'; xml_string "$data"
        printf '<key>ProgramArguments</key><array>\n'
        for argument in "$@"; do xml_string "$argument"; done
        printf '</array></dict></plist>\n'
    fi
}

install_files() {
    if [ -z "$binary" ]; then
        binary=$(command -v zdirstat) || die "Install or build zdirstat first, then supply --binary=/absolute/path/to/zdirstat."
    fi
    absolute "$binary"
    [ -x "$binary" ] && [ -f "$binary" ] || die "Executable unavailable: $binary"
    if [ -n "$source_config" ]; then
        absolute "$source_config"
        [ -f "$source_config" ] || die "Config file unavailable: $source_config"
    fi
    umask 022
    mkdir -p "$program" "$config_dir" "$(dirname -- "$definition")"
    mkdir -m 700 -p "$data"
    if [ -e "$config" ] && [ -n "$source_config" ]; then
        if [ -n "$validate_config" ]; then
            set -- service __validate-install-config --existing "$config" --candidate "$source_config" --scope "$scope"
            [ -z "$check_root" ] || set -- "$@" --check-root
            [ -z "$check_method" ] || set -- "$@" --check-method
            [ -z "$check_port" ] || set -- "$@" --check-port
            "$binary" "$@" || die "Existing configuration at $config cannot be used for this install."
        elif ! cmp -s "$source_config" "$config"; then
            die "Existing configuration at $config differs from the requested root. Preserve it and update it explicitly before reinstalling."
        fi
    fi
    # Replacing a Unix executable does not replace an already-running
    # process. Stop the previous installation before updating its files so a
    # subsequent start runs the new binary, and --start=false leaves it down.
    if [ -z "$stage" ] && [ -e "$definition" ]; then
        stop
    fi
    # Do not change ownership underneath a running old service, and do not
    # change it if config validation, stop, or writer-lease preflight fails.
    if [ "$scope" = system ] && [ -z "$stage" ]; then
        chown "$identity:$group" "$data"
        chmod 700 "$data"
    fi
    tmp=$(mktemp "$program/.install.XXXXXXXX")
    trap 'rm -f -- "$tmp"' EXIT
    cp -- "$binary" "$tmp"
    chmod 755 "$tmp"
    mv -f -- "$tmp" "$executable"
    if [ ! -e "$config" ]; then
        tmp=$(mktemp "$config_dir/.config.XXXXXXXX")
        if [ -n "$source_config" ]; then
            cat -- "$source_config" > "$tmp"
        else
            printf '[daemon]\nroots = []\n\n[api]\nport = 8118\n' > "$tmp"
        fi
        if [ "$scope" = system ] && [ -z "$stage" ]; then
            chgrp "$group" "$tmp"
            chmod 640 "$tmp"
        fi
        mv -f -- "$tmp" "$config"
    fi
    tmp=$(mktemp "$(dirname -- "$definition")/.zdirstat.XXXXXXXX")
    write_definition > "$tmp"
    [ "$backend" != launchctl ] || plutil -lint "$tmp" >/dev/null
    chmod 644 "$tmp"
    mv -f -- "$tmp" "$definition"
    trap - EXIT
}

require_install() {
    [ -f "$definition" ] ||
        die "No $scope installation for $name. Run --install=$scope with --name=$name."
}

require_executable() {
    [ -x "$executable" ] && [ -f "$executable" ] || die "Installed executable is missing: $executable"
}

select_control() {
    if [ -f "$executable" ] && [ -x "$executable" ]; then
        control=$executable
    elif [ -n "$control_binary" ] && [ -f "$control_binary" ] && [ -x "$control_binary" ]; then
        control=$control_binary
    elif [ "$action" = install ] && [ -n "$binary" ] && [ -f "$binary" ] && [ -x "$binary" ]; then
        control=$binary
    else
        die "The installed executable is missing: $executable. Supply --control-binary with a zdirstat executable for the writer-lease check."
    fi
}

prepare_lease_control() {
    lease_user=
    if [ "$scope" = system ]; then
        if [ "$backend" = systemd ]; then
            state_owner=$(stat -c '%u' -- "$data") || die "Cannot determine the owner of service state directory $data."
        else
            state_owner=$(stat -f '%u' "$data") || die "Cannot determine the owner of service state directory $data."
        fi
        case "$state_owner" in ''|*[!0-9]*) die "Invalid owner for service state directory $data." ;; esac
        if [ "$state_owner" != 0 ]; then
            command -v sudo >/dev/null 2>&1 || die 'sudo is required to check the writer lease as the service state owner.'
            lease_user=#$state_owner
            lock_path=$data/writer.lock
            if [ -e "$lock_path" ] &&
                { ! sudo -n -u "$lease_user" -- test -r "$lock_path" ||
                  ! sudo -n -u "$lease_user" -- test -w "$lock_path"; }; then
                die "The service state owner (UID $state_owner) cannot access $lock_path. Inspect its ownership and permissions before retrying; the existing lock was retained."
            fi
        fi
    fi
}

lease_stopped() {
    if [ -n "$lease_user" ]; then
        sudo -n -u "$lease_user" -- "$control" daemon stopped --data-dir "$data"
    else
        "$control" daemon stopped --data-dir "$data"
    fi
}

wait_stopped() {
    prepare_lease_control
    attempt=0
    # launchd can still list the old job while bootout is finishing. Wait for
    # the job to disappear as well as for the daemon to release its index.
    while { [ "$backend" = launchctl ] && launchctl print "$domain/$label" >/dev/null 2>&1; } ||
        ! lease_stopped 2>/dev/null; do
        attempt=$((attempt + 1))
        [ "$attempt" -lt 45 ] || die "Timed out waiting for $scope instance $name to stop and release its index. See $logs."
        sleep 1
    done
}

wait_ready() {
    attempt=0
    while :; do
        if report=$("$executable" daemon probe --data-dir "$data" --config "$config" 2>&1); then
            printf '%s\n' "$report"
            return
        fi
        attempt=$((attempt + 1))
        [ "$attempt" -lt 30 ] || die "API unavailable for $scope instance $name. $report See $logs. If the other scope owns the port, change [api].port in $config."
        sleep 1
    done
}

start() {
    if [ "$backend" = systemd ]; then
        systemctl_for_scope start "$unit"
    else
        launchctl enable "$domain/$label"
        if launchctl print "$domain/$label" >/dev/null 2>&1; then
            launchctl kickstart "$domain/$label"
        else
            launchctl bootstrap "$domain" "$definition"
        fi
    fi
    wait_ready
}

stop() {
    select_control
    # Do not stop a running service if its state owner cannot perform the
    # subsequent writer-lease check (for example, a legacy root-owned lock).
    prepare_lease_control
    if [ "$backend" = systemd ]; then
        systemctl_for_scope stop "$unit"
    else
        launchctl disable "$domain/$label"
        if launchctl print "$domain/$label" >/dev/null 2>&1; then
            launchctl bootout "$domain/$label"
        fi
    fi
    wait_stopped
}

case "$action" in
    install)
        install_files
        printf 'Identity %s\n' "$identity"
        if [ -n "$stage" ]; then
            printf 'State staged\n'
            exit 0
        fi
        if [ "$backend" = systemd ]; then
            systemctl_for_scope daemon-reload
            systemctl_for_scope enable "$unit"
        else
            launchctl enable "$domain/$label"
        fi
        printf 'State installed\n'
        ;;
    start) require_install; require_executable; start ;;
    stop) require_install; stop; printf 'State stopped\n' ;;
    restart) require_install; require_executable; stop; start ;;
    status)
        require_install
        if [ "$backend" = systemd ]; then
            systemctl_for_scope show "$unit" --property=LoadState,ActiveState,SubState,ExecMainStatus,User,MainPID
        elif ! launchctl print "$domain/$label"; then
            printf 'State not loaded in %s\n' "$domain"
        fi
        ;;
    remove)
        require_install
        domain_status=0
        if [ "$backend" = launchctl ] && [ "$scope" = user ]; then
            launchctl print "$domain" >/dev/null 2>&1 || domain_status=$?
        fi
        if [ "$domain_status" -eq 125 ]; then
            # An absent user domain cannot contain a loaded job. Still prove
            # the daemon released its index before removing the definition.
            select_control
            "$control" daemon stopped --data-dir "$data" >/dev/null 2>&1 ||
                die "The $domain launchd domain is unavailable and the service has not released its index. Stop it before removing the definition."
        elif [ "$domain_status" -ne 0 ]; then
            die "Cannot inspect the $domain launchd domain (exit $domain_status); the service was not removed."
        else
            stop
        fi
        if [ "$backend" = systemd ]; then systemctl_for_scope disable "$unit"; fi
        rm -- "$definition"
        if [ "$backend" = systemd ]; then systemctl_for_scope daemon-reload; fi
        printf 'State removed. Config and data retained.\n'
        ;;
esac
