#!/bin/bash
# Change exactly one UltraRDP setting. The running broker is left alone.
set +x
set +a
set -euo pipefail
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
umask 077
die() { printf 'UltraRDP: %s\n' "$*" >&2; exit 1; }
usage() { die 'Usage: sudo ./configure.sh resolution auto|WIDTHxHEIGHT  or  sudo ./configure.sh password'; }
[[ $(uname -s) == Darwin && $EUID == 0 ]] || die 'Run this script with sudo on the Mac.'
case ${1-} in
    resolution)
        [[ $# == 2 ]] || usage
        resolution=$2
        if [[ $resolution != auto ]]; then
            [[ $resolution =~ ^([1-9][0-9]{2,3})x([1-9][0-9]{2,3})$ ]] || die 'Use auto or WIDTHxHEIGHT, for example 1920x1080.'
            w=${BASH_REMATCH[1]} h=${BASH_REMATCH[2]}
            (( w >= 800 && w <= 4096 && h >= 600 && h <= 4096 && w % 2 == 0 && h % 2 == 0 && w*h <= 8847360 )) ||
                die 'Use even dimensions from 800x600 through 4096x4096 with at most 8847360 pixels.'
        fi
        ;;
    password) [[ $# == 1 ]] || usage ;;
    *) usage ;;
esac

base='/Library/Application Support/UltraRDP'
conf="$base/server.conf"
[[ -d "$base" && ! -L "$base" && $(stat -f %u:%Lp "$base") == 0:755 &&
   -f "$base/receipt" && ! -L "$base/receipt" && $(stat -f %u:%Lp "$base/receipt") == 0:600 &&
   -f "$conf" && ! -L "$conf" && $(stat -f %u:%g:%Lp "$conf") == 0:0:644 ]] ||
    die 'No trusted UltraRDP installation or configuration.'
read -r marker svc uid rest < "$base/receipt"
[[ $marker == local.ultrardp.v1 && -z $rest && $svc =~ ^[34][0-9][0-9]$ &&
   $uid =~ ^[1-9][0-9]{2,9}$ && $uid -ge 500 && $(id -u _ultrardp) == "$svc" &&
   $(dscl . -read /Users/_ultrardp UserShell) == 'UserShell: /usr/bin/false' ]] ||
    die 'Unexpected installation receipt or service account.'
[[ -d "$base/desktop" && ! -L "$base/desktop" && $(stat -f %u:%Lp "$base/desktop") == "$uid:711" ]] ||
    die 'Unexpected desktop ownership or permissions.'

# Stage in a directory controlled by root, never in a user-writable directory.
# Replace on the same volume only after all checks succeed.
tmp=$(mktemp "$base/.change.XXXXXXXX")
trap 'rm -f "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
chmod -N "$tmp"
if [[ $1 == resolution ]]; then
    awk 'NR<=3 {print} END {if (NR!=3 && NR!=4) exit 1}' "$conf" > "$tmp" ||
        die 'Expected three or four lines in server.conf.'
    printf '%s\n' "$resolution" >> "$tmp"
    chown root:wheel "$tmp"
    chmod 644 "$tmp"
    mv -fh "$tmp" "$conf"
    echo "Saved resolution $resolution."
else
    secret="$base/broker/rdp.secret"
    [[ -d "$base/broker" && ! -L "$base/broker" && $(stat -f %u:%Lp "$base/broker") == "$svc:700" &&
       -f "$secret" && ! -L "$secret" && $(stat -f %u:%Lp "$secret") == "$svc:600" ]] ||
        die 'Unexpected broker or password file permissions.'
    unset pass again
    IFS= read -r -s -p 'New RDP password (at least 9 characters): ' pass </dev/tty
    printf '\n'
    IFS= read -r -s -p 'Confirm RDP password: ' again </dev/tty
    printf '\n'
    [[ "$pass" == "$again" && ${#pass} -le 4095 && "$pass" != *$'\r'* ]] &&
        (export LC_ALL=en_US.UTF-8; [[ ${#pass} -ge 9 ]]) &&
        /usr/bin/iconv -f UTF-8 -t UTF-8 >/dev/null 2>&1 <<< "$pass" ||
        die 'Passwords differ or are outside the supported range.'
    printf '%s\n' "$pass" > "$tmp"
    unset pass again
    chmod 600 "$tmp"
    chown _ultrardp:daemon "$tmp"
    mv -fh "$tmp" "$secret"
    echo 'Saved the new RDP password.'
fi
echo 'The current settings remain active until the broker restarts.'
echo 'To apply the change, run sudo launchctl kickstart -k system/local.ultrardp.broker from SSH or the local console. This disconnects RDP.'
