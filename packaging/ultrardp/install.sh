#!/bin/bash
# UltraRDP for macOS. Run from an extracted, verified release.
set +x
set -euo pipefail
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
unset CDPATH
umask 022
die() { printf 'UltraRDP: %s\n' "$*" >&2; exit 1; }
absent() { [[ ! -e "$1" && ! -L "$1" ]] || die "Refusing to overwrite $1"; }
safe_dir() {
    [[ -d "$1" && ! -L "$1" && $(stat -f %u "$1") == 0 ]] || die "Unsafe directory: $1"
    local m
    m=$(stat -f %Lp "$1")
    (( (8#$m & 022) == 0 )) || die "Writable by group or others: $1"
}
[[ $(uname -s) == Darwin && $(uname -m) == arm64 ]] || die 'Use a native Apple silicon Mac terminal.'
cd -P "$(dirname "$0")"
src=$PWD
app=UltraRDP.app
exe=Contents/MacOS/UltraRDP
[[ -d "$app" && ! -L "$app" && -f "$app/$exe" && -x "$app/$exe" &&
    -f macrdp-vhid && ! -L macrdp-vhid && -x macrdp-vhid ]] || die 'Extract the complete release beside this script.'
# No links, devices, sockets or FIFOs may be copied into an elevated worker.
bad=$(find "$app" ! -type d ! -type f -print)
[[ -z "$bad" ]] || die 'Unexpected file type inside app bundle.'
[[ $(plutil -extract CFBundleIdentifier raw "$app/Contents/Info.plist") == local.ultrardp.app &&
   $(plutil -extract CFBundleExecutable raw "$app/Contents/Info.plist") == UltraRDP ]] || die 'Wrong application bundle.'
codesign --verify --strict "$app"
codesign --verify --strict macrdp-vhid
[[ -f configure.sh && ! -L configure.sh ]] || die 'Missing or linked configuration tool.'
/bin/bash -n configure.sh
[[ -f launch-ultrardp.sh && ! -L launch-ultrardp.sh ]] || die 'Missing or linked launcher.'
/bin/sh -n launch-ultrardp.sh
if [[ $# == 1 && "$1" == --check ]]; then
    echo 'Bundle, executable, helper and code signatures verified. No installation changes.'
    exit 0
fi
[[ $# -ge 2 && $# -le 4 ]] || die "Usage: sudo ./install.sh <mac-short-name> <LAN-IPv4> [port] [auto|WIDTHxHEIGHT]  or  ./install.sh --check"
[[ $EUID == 0 ]] || die 'Run the installation with sudo.'
user=$1
ip=$2
port=${3-3393}
resolution=${4-auto}
if [[ $resolution != auto ]]; then
    [[ $resolution =~ ^([1-9][0-9]{2,3})x([1-9][0-9]{2,3})$ ]] || die 'Use auto or WIDTHxHEIGHT, for example 1920x1080.'
    w=${BASH_REMATCH[1]} h=${BASH_REMATCH[2]}
    (( w >= 800 && w <= 4096 && h >= 600 && h <= 4096 && w % 2 == 0 && h % 2 == 0 && w*h <= 8847360 )) ||
        die 'Use even dimensions from 800x600 through 4096x4096 with at most 8847360 pixels.'
fi
[[ $user =~ ^[a-zA-Z][a-zA-Z0-9._-]{0,63}$ ]] || die 'Invalid local account short name.'
uid=$(id -u "$user") || die 'Unknown account.'
[[ $uid -ge 500 && $(dscl . -read "/Users/$user" UniqueID) == "UniqueID: $uid" ]] || die 'Choose a local, non-system account.'
[[ $port =~ ^[1-9][0-9]{0,4}$ ]] && (( port >= 1024 && port <= 65535 )) || die 'Choose a TCP port from 1024 through 65535.'
[[ $ip =~ ^[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}$ ]] || die 'Use dotted-decimal IPv4.'
IFS=. read -r a b c d <<< "$ip"
for v in "$a" "$b" "$c" "$d"; do
    [[ $v == 0 || $v != 0* ]] && (( v <= 255 )) || die 'Invalid IPv4 octet.'
done
(( (a == 10 || (a == 172 && b >= 16 && b <= 31) || (a == 192 && b == 168)) && d > 0 && d < 255 )) ||
    die 'Choose an RFC 1918 host address on a /24 LAN.'
ifconfig -a | awk -v ip="$ip" '$1=="inet" && $2==ip {ok=1} END{exit !ok}' || die 'The requested IPv4 address is not assigned to this Mac.'
if lsof -nP -iTCP:"$port" -sTCP:LISTEN >/dev/null; then die 'Another process is listening on the requested port.'; fi

base='/Library/Application Support/UltraRDP'
dest=/Applications/UltraRDP.app
helpers=/Library/PrivilegedHelperTools
account=_ultrardp
label=local.ultrardp
daemon='/Library/Application Support/org.pqrs/Karabiner-DriverKit-VirtualHIDDevice/Applications/Karabiner-VirtualHIDDevice-Daemon.app/Contents/MacOS/Karabiner-VirtualHIDDevice-Daemon'
[[ -x "$daemon" && ! -L "$daemon" && $(stat -f %u "$daemon") == 0 ]] || die 'Install the supplied Karabiner virtual HID package first.'
codesign --verify --strict -R='anchor apple generic and certificate leaf[subject.OU] = "G43BCU2T37"' "$daemon"
if pgrep -f "^$daemon" >/dev/null; then die 'A Karabiner virtual HID daemon is already running. Do not install a second manager.'; fi
for dir in '/Library/Application Support' /Library/LaunchAgents /Library/LaunchDaemons; do safe_dir "$dir"; done
if [[ -e "$helpers" || -L "$helpers" ]]; then safe_dir "$helpers"; fi
for path in "$base" "$dest" "$helpers/macrdp-vhid" /Library/Launch{Agents,Daemons}/local.*rdp-trial*.plist; do absent "$path"; done
for role in broker driver login desktop; do
    for dir in /Library/LaunchAgents /Library/LaunchDaemons; do absent "$dir/$label.$role.plist"; done
    for domain in system "gui/$uid"; do
        if launchctl print "$domain/$label.$role" >/dev/null 2>&1; then die "Already loaded: $domain/$label.$role"; fi
    done
done
if id "$account" >/dev/null 2>&1 || dscl . -read "/Users/$account" >/dev/null 2>&1; then die 'Service account already exists.'; fi
ids=$(dscl . -list /Users UniqueID)
svc=499
while (( svc >= 300 )); do
    if ! awk -v n="$svc" '$NF==n {used=1} END{exit !used}' <<< "$ids" && ! id -u "$svc" >/dev/null 2>&1; then break; fi
    (( svc -= 1 ))
done
(( svc >= 300 )) || die 'No available service UID.'
printf 'This grants remote control of the login screen and the unlocked desktop.\nUse a unique RDP password. Do not reuse your Mac password.\n'
unset pass again
IFS= read -r -s -p 'New RDP password (at least 9 characters): ' pass </dev/tty
printf '\n'
IFS= read -r -s -p 'Confirm RDP password: ' again </dev/tty
printf '\n'
[[ "$pass" == "$again" && ${#pass} -le 4095 && "$pass" != *$'\r'* ]] &&
    (export LC_ALL=en_US.UTF-8; [[ ${#pass} -ge 9 ]]) &&
    /usr/bin/iconv -f UTF-8 -t UTF-8 >/dev/null 2>&1 <<< "$pass" ||
    die 'Passwords differ or are outside the supported range.'
unset again

mkdir -m 755 "$base"
chown root:wheel "$base"
printf 'local.ultrardp.v1 %s %s\n' "$svc" "$uid" > "$base/receipt"
chmod 600 "$base/receipt"
install -o root -g wheel -m 755 configure.sh "$base/configure.sh"
trap 'rc=$?; if ((rc)); then echo "Installation incomplete. Review the error and run sudo ./uninstall.sh before retrying." >&2; fi' EXIT
if [[ ! -d "$helpers" ]]; then mkdir -m 755 "$helpers"; touch "$base/created-helper-dir"; fi
safe_dir "$helpers"
mkdir -m 755 "$dest"
# ditto the contents only into the new bundle. Preserve the signature.
ditto --noacl "$src/$app" "$dest"
bad=$(find "$dest" ! -type d ! -type f -print)
[[ -z "$bad" ]] || die 'Unexpected file type in installed bundle.'
chown -R root:wheel "$dest"
find "$dest" -type d -exec chmod 755 {} +
find "$dest" -type f -exec chmod 644 {} +
chmod 755 "$dest/$exe"
shasum -a 256 macrdp-vhid | awk '{print $1}' > "$base/helper.sha256"
install -o root -g wheel -m 755 macrdp-vhid "$helpers/macrdp-vhid"
codesign --verify --strict "$dest"
codesign --verify --strict "$helpers/macrdp-vhid"
mkdir -m 755 "$base/launchers"
chown root:wheel "$base/launchers"
job_names=(Broker Login Desktop)
for name in "${job_names[@]}"; do
    install -o root -g wheel -m 755 launch-ultrardp.sh "$base/launchers/UltraRDP $name"
done
for f in "$dest/$exe" "$helpers/macrdp-vhid"; do
    [[ $(stat -f %u:%g:%Lp "$f") == 0:0:755 ]] || die "Incorrect executable mode: $f"
done

dscl . -create "/Users/$account"
dscl . -create "/Users/$account" UserShell /usr/bin/false
dscl . -create "/Users/$account" Password '*'
dscl . -create "/Users/$account" IsHidden 1
dscl . -create "/Users/$account" RealName 'UltraRDP network service'
dscl . -create "/Users/$account" NFSHomeDirectory /var/empty
dscl . -create "/Users/$account" PrimaryGroupID 1
dscl . -create "/Users/$account" UniqueID "$svc"
[[ $(id -u "$account") == "$svc" ]] || die 'Cannot verify service identity.'
mkdir -m 711 "$base/login" "$base/desktop"
chown root:wheel "$base/login"
chown "$uid":staff "$base/desktop"
mkdir -m 700 "$base/broker"
(umask 077; printf '%s\n' "$pass" > "$base/broker/rdp.secret")
unset pass
chmod -N "$base/broker/rdp.secret"
chmod 600 "$base/broker/rdp.secret"
chown "$account":daemon "$base/broker/rdp.secret" "$base/broker"
printf '%s\n' "$user" "$ip" "$port" "$resolution" > "$base/server.conf"
chown root:wheel "$base/server.conf"
chmod 644 "$base/server.conf"
[[ $(stat -f %u:%g:%Lp "$base/server.conf") == 0:0:644 &&
   $(stat -f %u:%Lp "$base/broker/rdp.secret") == "$svc:600" &&
   $(stat -f %u:%Lp "$base/broker") == "$svc:700" &&
   $(stat -f %u:%Lp "$base/login") == 0:711 &&
   $(stat -f %u:%Lp "$base/desktop") == "$uid:711" ]] || die 'Runtime ownership or permissions failed verification.'

for role in broker driver login desktop; do
    name="$(printf '%s' "$role" | awk '{print toupper(substr($0,1,1)) substr($0,2)}')"
    args="<string>$base/launchers/UltraRDP $name</string><string>--continuous</string><string>$role</string>"
    keep='<true/>'
    extra=''
    owner=root
    dir=/Library/LaunchDaemons
    case "$role" in
        driver) args="<string>$daemon</string>" ;;
        broker)
            owner=$account
            extra="<key>UserName</key><string>$account</string><key>EnvironmentVariables</key><dict><key>MACRDP_BLANK_RECOVERY</key><string>0</string></dict>" ;;
        login)
            dir=/Library/LaunchAgents
            extra="<key>LimitLoadToSessionType</key><array><string>LoginWindow</string></array><key>EnvironmentVariables</key><dict><key>MACRDP_VHID_DAEMON_LABEL</key><string>$label.driver</string></dict>" ;;
        desktop)
            dir=/Library/LaunchAgents
            owner=$user
            keep='<dict><key>SuccessfulExit</key><false/></dict>'
            extra='<key>LimitLoadToSessionType</key><array><string>Aqua</string></array>' ;;
    esac
    touch "$base/$role.log"
    chown "$owner":admin "$base/$role.log"
    chmod 640 "$base/$role.log"
    file="$dir/$label.$role.plist"
    cat > "$base/job.tmp" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>$label.$role</string>
<key>ProgramArguments</key><array>$args</array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key>$keep
<key>ThrottleInterval</key><integer>6</integer>
<key>ProcessType</key><string>Interactive</string>
<key>AssociatedBundleIdentifiers</key><array><string>local.ultrardp.app</string></array>
<key>StandardErrorPath</key><string>$base/$role.log</string>
$extra
</dict></plist>
EOF
    plutil -lint "$base/job.tmp"
    install -o root -g wheel -m 644 "$base/job.tmp" "$file"
    [[ $(stat -f %u:%g:%Lp "$file") == 0:0:644 ]] || die "Incorrect job mode: $file"
done
rm "$base/job.tmp"
echo "Installed for $user on $ip:$port with resolution $resolution. Startup jobs will load at the next restart."
echo 'Enable the Karabiner driver, Screen Recording and Accessibility for UltraRDP before restarting.'
echo 'Keep a separate way to reach the Mac during your first login test.'
