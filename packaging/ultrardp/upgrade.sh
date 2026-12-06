#!/bin/bash
# Replace the application. Only 0.1.0 needs the configuration tool installed.
set -euo pipefail
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
unset CDPATH
umask 077
die() { printf 'UltraRDP: %s\n' "$*" >&2; exit 1; }
check_app() {
    local app=$1 version=$2 bad
    [[ -d "$app" && ! -L "$app" ]] || die "Missing or linked app: $app"
    bad=$(find "$app" ! -type d ! -type f -print)
    [[ -z "$bad" ]] || die "Unexpected file type inside $app"
    [[ -x "$app/Contents/MacOS/UltraRDP" &&
       $(plutil -extract CFBundleIdentifier raw "$app/Contents/Info.plist") == local.ultrardp.app &&
       $(plutil -extract CFBundleExecutable raw "$app/Contents/Info.plist") == UltraRDP &&
       $(plutil -extract CFBundleShortVersionString raw "$app/Contents/Info.plist") == "$version" ]] ||
        die "Expected UltraRDP $version at $app"
    codesign --verify --strict "$app"
}
protected() {
    [[ ! -L "$1" && $(stat -f %u:%Lp "$1") == "0:$2" ]] || die "Unsafe path: $1"
}
idle() {
    local sockets
    sockets=$(netstat -an -p tcp) || die 'Cannot check RDP sessions.'
    if awk -v port="$port" '$1 ~ /^tcp/ && $4 ~ ("[.]" port "$") && $6 == "ESTABLISHED" {busy=1} END {exit !busy}' <<< "$sockets" ||
       lsof -nP -a -u _ultrardp -iTCP -sTCP:ESTABLISHED >/dev/null; then
        die 'Disconnect RDP and use SSH or the local console for this upgrade.'
    fi
}
[[ $(uname -s) == Darwin && $(uname -m) == arm64 ]] || die 'Run on Apple silicon using a native terminal.'
cd -P "$(dirname "$0")"
check_app UltraRDP.app 0.3.4
[[ -f macrdp-vhid && ! -L macrdp-vhid && -x macrdp-vhid ]] || die 'Missing or linked helper.'
codesign --verify --strict macrdp-vhid
[[ -f configure.sh && ! -L configure.sh ]] || die 'Missing or linked configuration tool.'
/bin/bash -n configure.sh
if [[ $# == 1 && "$1" == --check ]]; then
    echo 'UltraRDP 0.3.4 payload verified. No changes made.'
    exit 0
fi
[[ $EUID == 0 && $# == 0 ]] || die 'Usage: sudo ./upgrade.sh  or  ./upgrade.sh --check'
base='/Library/Application Support/UltraRDP'
dest=/Applications/UltraRDP.app
helper=/Library/PrivilegedHelperTools/macrdp-vhid
for dir in '/Library/Application Support' "$base" /Library/PrivilegedHelperTools "$dest"; do
    [[ -d "$dir" ]] || die "Missing directory: $dir"
    protected "$dir" 755
done
for f in receipt server.conf helper.sha256; do
    [[ -f "$base/$f" && ! -L "$base/$f" && $(stat -f %u "$base/$f") == 0 ]] || die "Untrusted $f"
done
protected "$base/receipt" 600
protected "$base/server.conf" 644
read -r marker svc uid rest < "$base/receipt"
[[ $marker == local.ultrardp.v1 && -z $rest && $svc =~ ^[34][0-9][0-9]$ &&
   $uid =~ ^[1-9][0-9]{2,9}$ && $uid -ge 500 && $(id -u _ultrardp) == "$svc" &&
   $(dscl . -read /Users/_ultrardp UserShell) == 'UserShell: /usr/bin/false' ]] ||
    die 'Unexpected receipt or service identity.'
user=$(sed -n '1p' "$base/server.conf")
port=$(sed -n '3p' "$base/server.conf")
[[ $user =~ ^[a-zA-Z][a-zA-Z0-9._-]{0,63}$ && $(id -u "$user") == "$uid" &&
   $port =~ ^[1-9][0-9]{0,4}$ && $port -ge 1024 && $port -le 65535 ]] || die 'Invalid account or port.'
[[ -d "$base/broker" && ! -L "$base/broker" && $(stat -f %u:%Lp "$base/broker") == "$svc:700" &&
   -d "$base/desktop" && ! -L "$base/desktop" && $(stat -f %u "$base/desktop") == "$uid" ]] ||
    die 'Unexpected runtime directory ownership.'
previous=$(plutil -extract CFBundleShortVersionString raw "$dest/Contents/Info.plist")
case "$previous" in
    0.1.0)
        [[ ! -e "$base/configure.sh" && ! -L "$base/configure.sh" ]] || die 'Unexpected existing configuration tool.'
        ;;
    0.2.0|0.3.0|0.3.1|0.3.2|0.3.3)
        [[ -f "$base/configure.sh" ]] || die 'Missing installed configuration tool.'
        protected "$base/configure.sh" 755
        ;;
    *) die 'Upgrade requires an existing UltraRDP 0.1.0, 0.2.0, 0.3.0, 0.3.1, 0.3.2 or 0.3.3 installation.' ;;
esac
check_app "$dest" "$previous"
protected "$helper" 755
[[ -f "$helper" && $(shasum -a 256 "$helper" | awk '{print $1}') == "$(cat "$base/helper.sha256")" ]] ||
    die 'Installed helper does not match its receipt.'
cmp -s "$helper" macrdp-vhid || die 'The release requires a different helper. No changes made.'
idle

# The staging directory is a lock under a verified root-owned directory.
# Keep the original there until the new app passes verification in /Applications.
stage="$base/.upgrade-0.3.4"
mkdir -m 700 "$stage" || die 'Check for an interrupted upgrade before retrying.'
new="$stage/UltraRDP.app"
old="$stage/previous.app"
committed=0
new_id=''
finish() {
    local rc=$?
    trap - EXIT HUP INT TERM
    if [[ $committed == 0 && -d "$old" ]]; then
        if [[ -d "$dest" && ! -L "$dest" && $(stat -f %d:%i "$dest") == "$new_id" ]]; then
            mv -hn "$dest" "$new" || true
        fi
        if [[ ! -e "$dest" && ! -L "$dest" ]]; then mv -hn "$old" "$dest" || true; fi
        [[ ! -d "$old" ]] || die "Automatic rollback blocked. The original is safe at $old"
        echo 'Original UltraRDP restored.' >&2
        rc=1
    fi
    rm -rf "$stage"
    exit "$rc"
}
trap finish EXIT
trap 'exit 1' HUP INT TERM
[[ $(stat -f %d "$stage") == "$(stat -f %d "$dest")" ]] || die 'Staging and /Applications must share a volume.'
mkdir -m 755 "$new" "$new/Contents" "$new/Contents/MacOS" "$new/Contents/_CodeSignature"
for file in Info.plist _CodeSignature/CodeResources MacOS/UltraRDP; do
    mode=644
    if [[ $file == MacOS/UltraRDP ]]; then mode=755; fi
    install -o root -g wheel -m "$mode" "UltraRDP.app/Contents/$file" "$new/Contents/$file"
done
check_app "$new" 0.3.4
if [[ $previous == 0.1.0 ]]; then
    install -o root -g wheel -m 755 configure.sh "$stage/configure.sh"
    /bin/bash -n "$stage/configure.sh"
fi
new_id=$(stat -f %d:%i "$new")
idle
mv -hn "$dest" "$old"
[[ -d "$old" && ! -e "$dest" && ! -L "$dest" ]] || die 'Unable to move the old application.'
mv -hn "$new" "$dest"
[[ ! -L "$dest" && $(stat -f %d:%i "$dest") == "$new_id" ]] || die 'Application swap failed.'
check_app "$dest" 0.3.4
if [[ $previous == 0.1.0 ]]; then
    mv -hn "$stage/configure.sh" "$base/configure.sh"
    [[ ! -e "$stage/configure.sh" ]] || die 'Could not install the configuration tool.'
fi
committed=1
echo 'UltraRDP 0.3.4 is on disk. Existing settings, credentials, driver and jobs are unchanged.'
echo 'Verify Screen Recording and Accessibility for /Applications/UltraRDP.app. Restart the Mac when ready.'
echo 'For sound and clipboard, edit the Windows profile as described in DEPLOY.md and reconnect.'
