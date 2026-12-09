#!/bin/bash
# Removes this UltraRDP installation only. Karabiner is a separate product.
set +x
set -euo pipefail
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
unset CDPATH
umask 077
die() { printf 'UltraRDP: %s\n' "$*" >&2; exit 1; }
[[ $(uname -s) == Darwin && $EUID == 0 && $# == 0 ]] || die 'Usage: sudo ./uninstall.sh'
base='/Library/Application Support/UltraRDP'
app=/Applications/UltraRDP.app
helpers=/Library/PrivilegedHelperTools
helper=$helpers/macrdp-vhid
account=_ultrardp
label=local.ultrardp
[[ -d "$base" && ! -L "$base" && $(stat -f %u:%Lp "$base") == 0:755 &&
   -f "$base/receipt" && ! -L "$base/receipt" && $(stat -f %u:%Lp "$base/receipt") == 0:600 ]] ||
    die 'No trusted UltraRDP receipt. Nothing removed.'
read -r marker svc uid rest < "$base/receipt"
[[ $marker == local.ultrardp.v1 && -z $rest && $svc =~ ^[34][0-9][0-9]$ && $uid =~ ^[1-9][0-9]{2,9}$ && $uid -ge 500 ]] ||
    die 'Unexpected installation receipt.'
for dir in "$base/login" "$base/desktop" "$base/broker" "$helpers" "$app"; do
    [[ ! -L "$dir" ]] || die "Unexpected link: $dir"
done
if [[ -e "$app" ]]; then
    [[ $(stat -f %u "$app") == 0 && $(plutil -extract CFBundleIdentifier raw "$app/Contents/Info.plist") == local.ultrardp.app ]] ||
        die 'The installed app has changed. Check it manually.'
fi
if [[ -e "$helper" || -L "$helper" ]]; then
    [[ -f "$helper" && ! -L "$helper" && $(stat -f %u "$helper") == 0 &&
       -f "$base/helper.sha256" && ! -L "$base/helper.sha256" && $(stat -f %u "$base/helper.sha256") == 0 &&
       $(shasum -a 256 "$helper" | awk '{print $1}') == "$(cat "$base/helper.sha256")" ]] ||
        die 'The helper has changed. Check it manually.'
fi
if dscl . -read "/Users/$account" >/dev/null 2>&1; then
    [[ $(dscl . -read "/Users/$account" UniqueID) == "UniqueID: $svc" &&
       $(dscl . -read "/Users/$account" UserShell) == 'UserShell: /usr/bin/false' ]] ||
        die 'The service account has changed. Check it manually.'
fi
job_file() {
    case "$1" in
        broker|driver) printf '/Library/LaunchDaemons/%s.%s.plist\n' "$label" "$1" ;;
        login|desktop) printf '/Library/LaunchAgents/%s.%s.plist\n' "$label" "$1" ;;
    esac
}
for role in broker desktop login driver; do
    file=$(job_file "$role")
    if [[ -e "$file" || -L "$file" ]]; then
        [[ -f "$file" && ! -L "$file" && $(stat -f %u "$file") == 0 &&
           $(plutil -extract Label raw "$file") == "$label.$role" ]] || die "Unexpected job: $file"
    fi
done
# Stop networking first. Never unload unrelated jobs belonging to the vendor.
for role in broker desktop login driver; do
    file=$(job_file "$role")
    for domain in "gui/$uid" system; do
        if launchctl print "$domain/$label.$role" >/dev/null 2>&1; then
            launchctl bootout "$domain/$label.$role"
        fi
    done
    rm -f "$file"
done
# An active LoginWindow agent may be in a separate launchd session.
# Removing its plist prevents it returning after restart.
for n in 1 2 3 4 5; do
    if ! pgrep -f '^/Applications/UltraRDP\.app/Contents/MacOS/UltraRDP( |$)' >/dev/null; then break; fi
    sleep 1
done
if pgrep -f '^/Applications/UltraRDP\.app/Contents/MacOS/UltraRDP( |$)' >/dev/null; then
    die 'The jobs are off. Restart and rerun this script to remove a remaining worker safely.'
fi
if [[ -d "$app" ]]; then rm -rf /Applications/UltraRDP.app; fi
rm -f "$helper"
if [[ -f "$base/created-helper-dir" ]]; then rmdir "$helpers" 2>/dev/null || true; fi
for file in "$base"/{desktop,login}/frames.sock "$base"/broker/{rdp.secret,cert.pem,key.pem}; do
    rm -f "$file"
done
for dir in "$base"/{desktop,login,broker}; do
    if [[ -d "$dir" ]]; then rmdir "$dir" || die "Check leftover files in $dir before retrying."; fi
done
if dscl . -read "/Users/$account" >/dev/null 2>&1; then dscl . -delete "/Users/$account"; fi
rm -f "$base"/{broker,desktop,login,driver}.log "$base"/{created-helper-dir,helper.sha256,server.conf,configure.sh,transfer-dir,job.tmp}
launchers="$base/launchers"
if [[ -d "$launchers" && ! -L "$launchers" && $(stat -f %u:%Lp "$launchers") == 0:755 ]]; then
    rm -f "$launchers/UltraRDP Broker" "$launchers/UltraRDP Login" "$launchers/UltraRDP Desktop"
    rmdir "$launchers" 2>/dev/null || true
fi
rm "$base/receipt"
rmdir "$base" || echo 'The state directory contains extra files and was kept.'
echo 'UltraRDP removed. Revoke its Screen Recording and Accessibility grants in System Settings.'
echo 'Karabiner remains installed. Only remove the vendor driver separately if no other software needs it.'
