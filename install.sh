#!/usr/bin/env bash
#
# install.sh — installs, updates or removes apollo on this machine.
#
# Everything is built, imported and checked in a temporary directory first.
# Until the confirmation prompt, nothing on the system has been changed.
#
# By default this replaces /sbin/init, so every boot from then on uses
# apollo. Run it with --try first: that installs everything except that,
# and explains how to boot apollo once from the GRUB menu.
#
# See --help, and "Installing for real" in README.md.

set -euo pipefail

INSTALL_DIR=/apollo
CONFIG_DIR=/etc/apollo/services
LOG_DIR=/var/log/apollo
ROLLBACK_DIR="$INSTALL_DIR/rollback"
CTL_LINK=/usr/local/bin/apolloctl
BINARIES=(apollod apolloctl apollo-import)

usage() {
    cat <<EOF
usage: sudo $0 [options]

Installs apollo as this machine's init, using its current services. Run it
again to update apollo; units already in $CONFIG_DIR are kept.

What to do:
  --try            install, but leave /sbin/init alone
  --dry-run        show what would be installed, then stop
  --uninstall      put the previous init back (keeps your units)

Where services come from:
  --reimport       replace the units in $CONFIG_DIR (backed up first)
  --from INIT      runit, systemd, openrc, sysvinit, dinit or s6
                   (default: whatever is running now)
  --source DIR     directory to import from (required for s6)
  --only NAME      dinit and s6: import only this and what it needs

Other:
  -y, --yes        don't ask before making changes or rebooting
  --no-reboot      don't offer to reboot
  --skip-build     use what's already in target/release
  --no-login-ok    install even if there would be no login prompt
  -h, --help       show this
EOF
}

# --- output ------------------------------------------------------------------

if [ -t 1 ]; then
    BOLD=$'\e[1m' RED=$'\e[31m' YELLOW=$'\e[33m' RESET=$'\e[0m'
else
    BOLD='' RED='' YELLOW='' RESET=''
fi
step() { printf '%s==> %s%s\n' "$BOLD" "$*" "$RESET"; }
info() { printf '    %s\n' "$*"; }
warn() { printf '%swarning:%s %s\n' "$YELLOW" "$RESET" "$*" >&2; }
die() {
    printf '%serror:%s %s\n' "$RED" "$RESET" "$*" >&2
    exit 1
}

confirm() {
    [ "$ASSUME_YES" = 1 ] && return 0
    local reply=''
    read -r -p "$1 [y/N] " reply || true
    [[ "$reply" =~ ^([yY]|[yY][eE][sS])$ ]]
}

# --- arguments ---------------------------------------------------------------

ACTION=install
ASSUME_YES=0 SKIP_BUILD=0 REBOOT=1 REIMPORT=0 NO_LOGIN_OK=0
FROM='' SOURCE='' ONLY=''

while [ $# -gt 0 ]; do
    case "$1" in
        --try) ACTION=try ;;
        --dry-run) ACTION=dry-run ;;
        --uninstall) ACTION=uninstall ;;
        --reimport) REIMPORT=1 ;;
        --from | --source | --only)
            [ $# -ge 2 ] || die "$1 needs a value"
            case "$1" in
                --from) FROM=$2 ;;
                --source) SOURCE=$2 ;;
                --only) ONLY=$2 ;;
            esac
            shift
            ;;
        -y | --yes) ASSUME_YES=1 ;;
        --no-reboot) REBOOT=0 ;;
        --skip-build) SKIP_BUILD=1 ;;
        --no-login-ok) NO_LOGIN_OK=1 ;;
        -h | --help) usage; exit 0 ;;
        *) usage >&2; die "unknown option: $1" ;;
    esac
    shift
done

[ "$(id -u)" -eq 0 ] || die "this needs root: sudo $0"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="$REPO_ROOT/target/release"

STAGE="$(mktemp -d)"
CHANGING=''
cleanup() {
    local status=$?
    rm -rf "$STAGE"
    if [ "$status" -ne 0 ]; then
        if [ -n "$CHANGING" ]; then
            printf '%sStopped while %s.%s /sbin/init is now: %s\n' "$RED" "$CHANGING" "$RESET" \
                "$(readlink /sbin/init || echo 'not a symlink')" >&2
            printf 'To put the previous init back: sudo %s --uninstall\n' "$0" >&2
        else
            echo "Nothing on the system was changed." >&2
        fi
    fi
}
trap cleanup EXIT

# --- init handling -----------------------------------------------------------

apollo_is_init() { [ "$(readlink -f /sbin/init || true)" = "$INSTALL_DIR/apollod" ]; }

# Puts a prepared file or symlink in place in one step, so a crash or power
# cut can't leave the machine without an /sbin/init.
replace_init() { mv -f "$1" /sbin/init && sync; }

# Prints the name of the init that's running now.
running_init() {
    local exe
    exe="$(readlink /proc/1/exe || true)"
    exe="$(basename "${exe% (deleted)}")"
    case "$exe" in
        apollod | runit | systemd | dinit) echo "$exe" ;;
        openrc-init) echo openrc ;;
        s6-svscan) echo s6 ;;
        init | busybox)
            if [ -d /run/openrc ]; then echo openrc; else echo sysvinit; fi
            ;;
        *) echo "unknown ($exe)" ;;
    esac
}

write_rollback_script() {
    cat >"$ROLLBACK_DIR/rollback.sh" <<'EOF'
#!/bin/sh
# Undoes install.sh's change to /sbin/init. Pass the root of the system to
# fix: / on the running system, or wherever a live USB has it mounted.
set -eu
[ $# -eq 1 ] || { echo "usage: $0 </ or /path/to/mounted/root>" >&2; exit 1; }
ROOT="${1%/}"
BACKUP="$ROOT/apollo/rollback"
NEW="$ROOT/sbin/init.apollo-new"
rm -f "$NEW"
if [ -f "$BACKUP/sbin-init.symlink-target" ]; then
    ln -s "$(cat "$BACKUP/sbin-init.symlink-target")" "$NEW"
elif [ -f "$BACKUP/sbin-init.orig" ]; then
    cp -p "$BACKUP/sbin-init.orig" "$NEW"
else
    echo "no backup found in $BACKUP, nothing to restore" >&2
    exit 1
fi
mv -f "$NEW" "$ROOT/sbin/init"
sync
echo "restored $ROOT/sbin/init"
EOF
    chmod 755 "$ROLLBACK_DIR/rollback.sh"
}

switch_init() {
    if apollo_is_init; then
        info "/sbin/init already is apollo"
        return
    fi
    mkdir -p "$ROLLBACK_DIR"
    # Only ever keep one backup, or rollback.sh could pick an outdated one.
    rm -f "$ROLLBACK_DIR/sbin-init.symlink-target" "$ROLLBACK_DIR/sbin-init.orig"
    if [ -L /sbin/init ]; then
        readlink /sbin/init >"$ROLLBACK_DIR/sbin-init.symlink-target"
    elif [ -e /sbin/init ]; then
        cp -p /sbin/init "$ROLLBACK_DIR/sbin-init.orig"
    else
        die "this machine has no /sbin/init to replace"
    fi
    write_rollback_script
    sync
    rm -f /sbin/init.apollo-new
    ln -s "$INSTALL_DIR/apollod" /sbin/init.apollo-new
    replace_init /sbin/init.apollo-new
    info "previous init backed up in $ROLLBACK_DIR"
}

# --- uninstall ---------------------------------------------------------------

if [ "$ACTION" = uninstall ]; then
    if apollo_is_init; then
        [ -x "$ROLLBACK_DIR/rollback.sh" ] || die "no $ROLLBACK_DIR/rollback.sh to restore from"
        echo "This puts the previous /sbin/init back. Your units in $CONFIG_DIR and the"
        echo "files in $INSTALL_DIR are kept."
        confirm "Continue?" || die "cancelled"
        CHANGING="restoring /sbin/init"
        # Refreshed first, since an older install.sh may have written it.
        write_rollback_script
        "$ROLLBACK_DIR/rollback.sh" /
        CHANGING=''
    else
        info "/sbin/init isn't apollo, so there's nothing to restore"
    fi
    if [ "$(readlink "$CTL_LINK" || true)" = "$INSTALL_DIR/apolloctl" ]; then
        rm -f "$CTL_LINK"
    fi
    echo
    if [ "$(running_init)" = apollod ]; then
        echo "apollo is still running until you reboot: sudo $INSTALL_DIR/apolloctl reboot"
        echo "After that you can delete $INSTALL_DIR, /etc/apollo and $LOG_DIR."
    else
        echo "Done. You can delete $INSTALL_DIR, /etc/apollo and $LOG_DIR."
    fi
    exit 0
fi

# --- build -------------------------------------------------------------------

# Builds as whoever ran sudo, not root: they have the Rust toolchain, and
# root-owned files in target/ would break their next build.
build() {
    local user="${SUDO_USER:-}"
    # shellcheck disable=SC2016 # expanded by the inner shell
    local script='cd "$1" && PATH="$HOME/.cargo/bin:$PATH" &&
        { command -v cargo >/dev/null || { echo "cargo not found: install Rust first" >&2; exit 1; }; } &&
        cargo build --release --locked --target-dir target'
    if [ -n "$user" ] && [ "$user" != root ] && sudo -H -u "$user" test -w "$REPO_ROOT"; then
        # Older versions of this script did build as root.
        if [ -d "$REPO_ROOT/target" ]; then chown -Rh "$user" "$REPO_ROOT/target"; fi
        sudo -H -u "$user" sh -c "$script" sh "$REPO_ROOT"
    else
        sh -c "$script" sh "$REPO_ROOT"
    fi
}

if [ "$SKIP_BUILD" = 0 ]; then
    step "Building"
    build || die "the build failed"
fi
for bin in "${BINARIES[@]}"; do
    [ -x "$BIN_DIR/$bin" ] || die "$BIN_DIR/$bin is missing; run without --skip-build"
done

# --- units -------------------------------------------------------------------

UNITS="$STAGE/units"
mkdir "$UNITS"

import() { "$BIN_DIR/apollo-import" "$@" || die "importing from $FROM failed"; }

# The runlevel a SysV init machine boots into.
default_runlevel() {
    local level
    level="$(sed -n 's/^[^#:]*:\([0-9]\):initdefault:.*/\1/p' /etc/inittab 2>/dev/null | head -n 1)"
    echo "${level:-2}"
}

import_units() {
    local dir inittab=()
    if [ -f /etc/inittab ]; then inittab=(--inittab /etc/inittab); fi
    local only=()
    if [ -n "$ONLY" ]; then only=(--only "$ONLY"); fi
    case "$FROM" in
        runit)
            dir="${SOURCE:-/etc/runit/runsvdir/current}"
            # Not every runit distro has that; /var/service is the other name.
            if [ -z "$SOURCE" ] && [ ! -d "$dir" ]; then dir=/var/service; fi
            import runit "$dir" "$UNITS"
            ;;
        systemd)
            if [ -n "$SOURCE" ]; then
                import systemd "$SOURCE" "$UNITS"
            else
                for dir in /etc/systemd/system/multi-user.target.wants \
                    /etc/systemd/system/graphical.target.wants \
                    /usr/lib/systemd/system/multi-user.target.wants; do
                    if [ -d "$dir" ]; then import systemd "$dir" "$UNITS"; fi
                done
            fi
            # logind and the like only work with systemd itself running.
            for dir in "$UNITS"/systemd-*.toml; do
                [ -e "$dir" ] || continue
                info "leaving out $(basename "$dir" .toml): it needs systemd"
                rm "$dir"
            done
            # Expects systemd to hand it a socket.
            if grep -qs 'address=systemd:' "$UNITS/dbus.toml"; then
                cp "$REPO_ROOT/examples/network/dbus.toml" "$UNITS/dbus.toml"
            fi
            ;;
        openrc) import openrc "${SOURCE:-/etc/runlevels/default}" "$UNITS" "${inittab[@]}" ;;
        sysvinit)
            import sysvinit "${SOURCE:-/etc/rc$(default_runlevel).d}" "$UNITS" "${inittab[@]}"
            ;;
        dinit)
            dir="$SOURCE"
            for try in /etc/dinit.d /usr/lib/dinit.d /lib/dinit.d; do
                if [ -z "$dir" ] && [ -f "$try/boot" ]; then dir="$try"; fi
            done
            [ -n "$dir" ] || die "couldn't find dinit's 'boot' service; use --source"
            import dinit "$dir" "$UNITS" --only "${ONLY:-boot}"
            ;;
        s6)
            [ -n "$SOURCE" ] || die "s6 keeps its services wherever you put them: use --source DIR"
            import s6 "$SOURCE" "$UNITS" "${only[@]}"
            ;;
        *) die "can't import from '$FROM'; use --from (see --help)" ;;
    esac
}

has_unit() { grep -Eqs "^(name|exec) = .*$1" "$UNITS"/*.toml; }

# Prints the first of its arguments that's an executable.
first_program() {
    local p
    for p in "$@"; do
        if [ -x "$p" ]; then echo "$p"; return; fi
    done
}

# Adds what most inits start from their own boot scripts, so an import
# doesn't find it: a login prompt and device setup.
add_missing_units() {
    local prog
    if ! has_unit getty; then
        prog="$(first_program /sbin/agetty /usr/sbin/agetty /usr/bin/agetty)"
        if [ -n "$prog" ]; then
            sed "s|/sbin/agetty|$prog|" "$REPO_ROOT/examples/getty/getty-tty1.toml" \
                >"$UNITS/getty-tty1.toml"
            info "added getty-tty1, a login prompt"
        fi
    fi
    if ! has_unit udev; then
        prog="$(first_program /usr/lib/systemd/systemd-udevd /lib/systemd/systemd-udevd \
            /usr/lib/eudev/udevd /usr/lib/udev/udevd /sbin/udevd /usr/sbin/udevd /usr/bin/udevd)"
        if [ -n "$prog" ]; then
            sed "s|/usr/lib/systemd/systemd-udevd|$prog|" "$REPO_ROOT/examples/network/udevd.toml" \
                >"$UNITS/udevd.toml"
            cp "$REPO_ROOT/examples/network/udev-trigger.toml" "$UNITS/"
            info "added udevd and udev-trigger, which set up devices"
        else
            warn "no udevd found: drivers for things like network cards may not load"
        fi
    fi
}

NEW_UNITS=0
if [ "$REIMPORT" = 0 ] && compgen -G "$CONFIG_DIR/*.toml" >/dev/null; then
    step "Checking the units in $CONFIG_DIR"
    if [ -n "$FROM$SOURCE$ONLY" ]; then
        die "$CONFIG_DIR already has units; add --reimport to replace them"
    fi
    cp "$CONFIG_DIR"/*.toml "$UNITS/"
else
    NEW_UNITS=1
    if [ -z "$FROM" ]; then
        FROM="$(running_init)"
        [ "$FROM" != apollod ] || die "apollo is already running; say what to import with --from"
    fi
    step "Importing services from $FROM"
    import_units
    add_missing_units
    step "Checking the imported units"
fi

CHECK_STATUS=0
CHECK="$("$BIN_DIR/apollod" --check --config-dir "$UNITS" 2>&1)" || CHECK_STATUS=$?
printf '%s\n' "$CHECK" | sed 's/^/    /'
case "$CHECK_STATUS" in
    0) ;;
    2)
        warn "the units listed above won't start"
        if [ "$NEW_UNITS" = 0 ]; then info "--reimport may fix them"; fi
        ;;
    *) die "apollo wouldn't boot with these units" ;;
esac

# Booting to no login prompt needs a live USB to get out of.
has_login() {
    local f name
    for f in "$UNITS"/*.toml; do
        grep -Eqs '^(name|exec) = .*getty' "$f" || continue
        name="$(sed -n 's/^name = "\(.*\)".*/\1/p' "$f" | head -n 1)"
        if ! grep -Fq "problem: $name: " <<<"$CHECK"; then return 0; fi
    done
    return 1
}
if ! has_login; then
    if [ "$NO_LOGIN_OK" = 0 ]; then
        die "no working login prompt (getty) in these units, so you'd be locked out.
       Try --reimport, add one from examples/getty, or use --no-login-ok"
    fi
    warn "there will be no login prompt"
fi

# --- confirm -----------------------------------------------------------------

echo
echo "This will:"
info "- install apollo to $INSTALL_DIR"
if [ "$NEW_UNITS" = 1 ]; then
    info "- write $(find "$UNITS" -name '*.toml' | wc -l) units to $CONFIG_DIR"
else
    info "- keep the units in $CONFIG_DIR"
fi
if [ "$ACTION" = try ]; then
    info "- leave /sbin/init alone"
elif apollo_is_init; then
    info "- keep apollo as /sbin/init"
else
    info "- ${BOLD}replace /sbin/init${RESET}, so every boot uses apollo (undo: --uninstall)"
    if [ "$NEW_UNITS" = 1 ] && [ "$FROM" != runit ]; then
        warn "switching over from $FROM hasn't been tested on a real machine; use --try first"
    fi
fi
echo
if [ "$ACTION" = dry-run ]; then
    if [ "$NEW_UNITS" = 1 ]; then
        for f in "$UNITS"/*.toml; do
            printf '%s--- %s%s\n' "$BOLD" "$(basename "$f")" "$RESET"
            cat "$f"
        done
    fi
    echo "Dry run: nothing on the system was changed."
    exit 0
fi
confirm "Continue?" || die "cancelled"

# --- install -----------------------------------------------------------------

CHANGING="installing to $INSTALL_DIR"
step "Installing"
install -d -m 755 "$INSTALL_DIR"
for bin in "${BINARIES[@]}"; do
    # Not overwritten in place: apollod may be running from here as PID 1.
    install -m 755 "$BIN_DIR/$bin" "$INSTALL_DIR/$bin.new"
    mv -f "$INSTALL_DIR/$bin.new" "$INSTALL_DIR/$bin"
done
# Tools that imported scripts expect from their old init. Only apollo's own
# units see this directory, so the real ones keep working elsewhere.
install -d -m 755 "$INSTALL_DIR/compat"
ln -sfn ../apolloctl "$INSTALL_DIR/compat/sv"
if [ ! -e "$CTL_LINK" ] && [ ! -L "$CTL_LINK" ] && [ -d "$(dirname "$CTL_LINK")" ]; then
    ln -s "$INSTALL_DIR/apolloctl" "$CTL_LINK"
fi
install -d -m 755 "$CONFIG_DIR" "$LOG_DIR"

if [ "$NEW_UNITS" = 1 ]; then
    CHANGING="writing units to $CONFIG_DIR"
    if compgen -G "$CONFIG_DIR/*.toml" >/dev/null; then
        backup="$ROLLBACK_DIR/services-$(date +%Y%m%d-%H%M%S)"
        install -d -m 700 "$backup"
        mv "$CONFIG_DIR"/*.toml "$backup/"
        info "previous units backed up in $backup"
    fi
    install -m 600 "$UNITS"/*.toml "$CONFIG_DIR/"
fi

if [ "$ACTION" = try ]; then
    CHANGING=''
    cat <<EOF

${BOLD}Done.${RESET} To boot apollo once:

  1. Reboot. In the GRUB menu, highlight your usual entry and press e.
  2. Add this to the end of the line starting with "linux":
         init=$INSTALL_DIR/apollod
  3. Press Ctrl-X.

The next normal boot goes back to your current init. If it works, run this
script again without --try to make it permanent.
EOF
    exit 0
fi

CHANGING="replacing /sbin/init"
switch_init
CHANGING=''

echo
echo "${BOLD}Done.${RESET} apollo starts at the next boot. If that goes wrong, boot a live USB,"
echo "mount this system and run: <mountpoint>$ROLLBACK_DIR/rollback.sh <mountpoint>"
if [ "$REBOOT" = 1 ] && confirm "Reboot now?"; then
    if [ "$(running_init)" = apollod ]; then
        "$INSTALL_DIR/apolloctl" reboot
    else
        reboot
    fi
fi
