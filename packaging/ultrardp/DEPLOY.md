# Deploy UltraRDP

UltraRDP 0.3.5 accepts RDP passwords of at least nine characters and gives its three startup jobs distinct names in Background App Activity.

This is an unsupported personal build for one Apple silicon Mac, one local user and a trusted /24 LAN. Use it at your own risk. The installer adds a privileged login worker and a virtual input driver service. **Anyone with the RDP password can control the unlocked Mac.** Disconnecting does not lock it. Lock the Mac before you leave. Never forward this port to the Internet.

## Upgrade from 0.1.0 through 0.3.4

Keep SSH or a local console available. Download the [0.3.5 ZIP and SHA256SUMS](https://github.com/agsoler/UltraRDP/releases/tag/ultrardp-0.3.5) to an empty folder. The existing driver and helper stay in place. Review the signing notes in section 2. Close the RDP connection, leave the Mac signed in and run these commands from that folder on the Mac.

```sh
grep '  UltraRDP-0.3.5-arm64.zip$' SHA256SUMS | shasum -a 256 -c - &&
ditto -x -k UltraRDP-0.3.5-arm64.zip . &&
cd UltraRDP-0.3.5-arm64 &&
./upgrade.sh --check &&
sudo ./upgrade.sh
```

Stop if verification fails. The upgrade checks the installed version and helper, replaces the app and updates the password command. It preserves your password, certificate, account and server settings. It adds named launchers to standard startup jobs and preserves custom startup commands. Running processes stay on the previous version until restart.

The app identifier is unchanged, but macOS may still tie privacy grants to the old binary. Refresh the existing entry in both panes listed in section 3. If necessary, select UltraRDP, click **−**, then add the installed copy again with **+**. Save work and restart the Mac. Keep your existing Windows profile. For older profiles, check [Sound and clipboard](#sound-and-clipboard). After reconnecting, [test recovery from display sleep](#check-display-sleep-recovery).

## 1. Check the Mac and keep a way back in

- Use a native arm64 Terminal and an administrator account. The deployment target is macOS 15. Testing was on macOS 27.2. Use Windows mstsc with H.264 support.
- Keep a physical keyboard and display, SSH or working Screen Sharing for recovery. Back up the Mac first. Leave automatic login off to test the login window. With FileVault enabled the encrypted preboot screen requires separate unlock before these services can start.
- Reserve the Mac's LAN IPv4 address. Both machines must share its first three octets. Choose an unused TCP port from 1024 through 65535. The default is 3393. Restrict inbound access to trusted clients with your network firewall.
- This release assumes a dedicated Mac. Stop other virtual display and RDP servers for testing. If you already have Karabiner-Elements, its daemon or another virtual HID installation, **stop here**. Installing a second manager can disrupt an existing setup. The supplied driver installer replaces existing vendor files.
- Do not run the old macrdp installers, start the app from Finder or enable a second listener. Use the scripts from the release zip.

## 2. Download and verify

Put these three assets from the [release](https://github.com/agsoler/UltraRDP/releases/tag/ultrardp-0.3.5) in one empty folder and change to that folder in Terminal.

- `UltraRDP-0.3.5-arm64.zip`
- `Karabiner-DriverKit-VirtualHIDDevice-8.9.0.pkg`
- `SHA256SUMS`

```sh
shasum -a 256 -c SHA256SUMS
pkgutil --check-signature Karabiner-DriverKit-VirtualHIDDevice-8.9.0.pkg
ditto -x -k UltraRDP-0.3.5-arm64.zip .
cd UltraRDP-0.3.5-arm64
./install.sh --check
```

Both files must report OK. Verify the driver's trusted installer signature from Fumihiko Takayama, team **G43BCU2T37**. The app and helper are locally ad hoc signed, without Apple notarization. Checksums verify file integrity and the local signature checks detect changes. Neither proves the publisher's identity. Inspect the scripts and source first. If macOS blocks a file, review the specific warning in Privacy & Security. Do not disable Gatekeeper or SIP. Build from reviewed source if you prefer.

## 3. Install the driver and the server

From the extracted directory, install the unmodified vendor package. Run the activation command as the logged-in user.

```sh
sudo installer -pkg ../Karabiner-DriverKit-VirtualHIDDevice-8.9.0.pkg -target /
/Applications/.Karabiner-VirtualHIDDevice-Manager.app/Contents/MacOS/Karabiner-VirtualHIDDevice-Manager activate
```

Approve **Karabiner-DriverKit-VirtualHIDDevice** in **System Settings → General → Login Items & Extensions → Driver Extensions**. The activation command may wait for that approval. Check `systemextensionsctl list` for **activated enabled**. Package 8.9.0 contains extension 1.8.0.

Run the following in Terminal as the intended user. Replace the example address with the Mac's assigned LAN address. `id -un` prints the Mac short name. The port and display mode are optional. Both default to the values shown.

```sh
id -un
sudo ./install.sh "$(id -un)" 10.42.7.20 3393 auto
```

Enter your Mac administrator password at sudo, then set a separate, unique RDP password on one line. Use at least nine characters and at most 4,095 UTF-8 bytes. The server stores it as plaintext in a mode 0600 file inside the service account's mode 0700 folder. Protect backups accordingly. The script refuses an existing installation. It does not enable automatic login or add firewall exceptions.

In **System Settings → Privacy & Security**, add `/Applications/UltraRDP.app` with **+** and **Command+Shift+G** in both **Screen & System Audio Recording** and **Device Control and Data Access** (called **Accessibility** on some versions). Enable both switches. Allow local network and incoming connections if macOS asks and you trust the network.

## 4. Test the first boot

Save work and restart with the recovery path available. In a separate trusted SSH connection you can check the listener and the server-generated certificate after startup.

Under **System Settings → General → Login Items & Extensions**, Background App Activity identifies the network listener as **UltraRDP Broker**, the pre-login session as **UltraRDP Login**, and the signed-in session as **UltraRDP Desktop**. Keep all three enabled for the login-to-desktop handoff. macOS may keep an old UltraRDP entry in the list after an upgrade.

```sh
sudo lsof -nP -iTCP:3393 -sTCP:LISTEN
sudo openssl x509 -in '/Library/Application Support/UltraRDP/broker/cert.pem' -noout -fingerprint -sha256
sudo openssl x509 -in '/Library/Application Support/UltraRDP/broker/cert.pem' -noout -fingerprint -sha1
```

1. Copy `UltraRDP.rdp` to Windows. Edit it as text. Replace `mac-host.local` with the Mac's name or address, `3393` with your port and `\operator` with a backslash followed by the Mac short name. It contains no saved password.
2. Open the profile. Compare the certificate thumbprint with the matching algorithm above before trusting it. Use your **RDP password** for Windows authentication.
3. At the Mac login window, use your **Mac password**. The original login display is scaled to fit the requested size. A short pause is expected while the desktop takes over. The window should stay open.
4. Check pointing, dragging, typing, keyboard layout and reconnecting. The login handler maps Unicode events using a US layout. Check punctuation if using another layout. The desktop uses a matching display or creates a virtual one. There is no dynamic resolution switching.

### Check lock and unlock

1. With the desktop open in Remote Desktop, choose **Apple menu → Lock Screen**. Wait for the password field, click it and unlock with the Mac password. Confirm that the same window returns to the desktop.
2. Lock the Mac again. Close the Windows RDP window while the Mac remains locked. Reconnect with the RDP password, then unlock macOS with the Mac password. Check typing and pointer control. Clipboard and sound should resume after unlock.

Both checks passed on 0.3.3 after a headless restart. In an earlier session, macOS rejected the password on reconnect. We could not reproduce that failure after the restart. If input looks wrong, click the password field, type three harmless letters, check for three dots and erase them. Check Caps Lock, the keyboard layout and the number row before retrying. Stop after a rejection and use your recovery access to avoid an account lockout. Never type your password into a visible text field for diagnosis.

### Check display sleep recovery

UltraRDP 0.3.4 requests a display wake on remote input and refreshes the H.264 picture when screen capture resumes. The Mac must be awake and reachable on the network. Your display timeout and screen lock settings stay in effect.

1. Keep the RDP window connected and choose **Apple menu → Lock Screen**. Wait for the display to sleep. To test immediately, run `pmset displaysleepnow` from a separate SSH session on the Mac. This turns off the display without changing the sleep timer.
2. In the same RDP window, move the pointer or press and release Shift. Wait for a fresh lock screen before typing. Check that the clock is current and the password field responds. Unlock with the Mac password.
3. Drag a window and type in Finder. Confirm that the picture updates across the entire desktop without reconnecting. Repeat the test after a second sleep cycle.

If the picture stays frozen, compare `pmset -g log` with the timestamps in `/Library/Application Support/UltraRDP/desktop.log`. Look for display off and on events and a capture restart. A stopped capture during sleep is expected. If the display stays asleep, run `caffeinate -u -t 5` over SSH to request a temporary wake. This leaves a locked session locked.

## Sound and clipboard

The bundled Windows profile enables Mac sound playback and two-way clipboard sharing after sign-in. During redirected playback UltraRDP mutes the Mac's default output if it has a mute switch. Control listening volume in Windows. A normal disconnect restores the previous mute state. If the app is forcibly killed, you may need to unmute the Mac manually. The pre-login worker has no access to either channel's desktop content. You still type your Mac password at the login screen.

To update an existing profile, close Remote Desktop, open the `.rdp` file in a text editor and replace the matching lines. Add any missing line once. Save and reconnect.

```text
audiomode:i:0
audiocapturemode:i:0
redirectclipboard:i:1
```

In Remote Desktop Connection, the equivalent settings are **Show Options → Local Resources → Remote audio → Settings → Play on this computer** and **Do not record**. Select **Clipboard** under **Local devices and resources**. Leave drive redirection disabled.

1. **Sound.** After sign-in, play a short sound on the Mac. In Mac Terminal, try `afplay /System/Library/Sounds/Glass.aiff`. Listen on the Windows playback device. The Windows microphone stays local.
2. **Windows to Mac.** Copy a fresh line such as `London → Zürich £42` in Notepad. Use **Edit → Paste** in TextEdit. If macOS asks about pasting from another app, allow access for UltraRDP if you trust the connection.
3. **Mac to Windows.** Copy a different line in TextEdit and paste it into Notepad. Repeat after disconnecting and reconnecting. Use fresh text for each test. The clipboard carries fresh Unicode plain text up to 1 MiB in UTF-8. It skips Mac clipboard items marked concealed, transient or remote. If macOS asks whether UltraRDP may paste from other apps, allow it for Mac-to-Windows copies. Images and rich formatting are outside its scope.

**Privacy.** Text and files copied while connected can reach the other computer, including passwords and tokens. To disable sharing, set `redirectclipboard:i:0` and reconnect. To disable remote playback, set `audiomode:i:2` and reconnect. Neither change requires a Mac restart.

## File copy and paste

This uses the Remote Desktop clipboard. Leave drive redirection off. The login screen has no access to file transfers. Copy files **after** the desktop appears. Before a Windows-to-Mac transfer, configure a private directory on a mounted local APFS volume. Use a new directory owned by the Mac desktop user. Substitute your own volume and path below.

```sh
dest='/Volumes/Example/UltraRDP-Transfers'
mkdir -m 700 "$dest"
printf '%s\n' "$dest" | sudo tee '/Library/Application Support/UltraRDP/transfer-dir' >/dev/null
sudo chown root:wheel '/Library/Application Support/UltraRDP/transfer-dir'
sudo chmod 644 '/Library/Application Support/UltraRDP/transfer-dir'
```

Allow removable volume access for UltraRDP if prompted. An absent or unsafe staging directory disables incoming file staging. The server will never substitute a system temporary directory. The files in the staging area are temporary, so always paste into a separate destination. Leave the source and destination volumes mounted and stay connected until the copy completes.

- **Explorer to Finder** — Select a file or the folder itself and press Ctrl+C in Explorer. Windows Remote Desktop sends relative paths over its clipboard channel. Leave drive redirection off. UltraRDP starts downloading the selection into the private directory immediately, even if you never paste. Finder receives the file URLs only after every file has arrived. For a large selection, allow time for the transfer before choosing Edit → Paste Item in the destination folder. Check the pasted files before deleting your originals. Some Windows shell extensions intercept archive copies.
- **Finder to Explorer** — Select a file in Finder and choose Edit → Copy. Open the destination in Windows Explorer and press Ctrl+V. A new copy replaces the previous offer. Do not change the clipboard while a transfer is running.

**Verify a folder transfer.** Copy a small folder containing a file and a nested folder with a different file. In an empty Finder window choose Edit → Paste Item. Check that the outer folder and its subfolder are present. Open both files and compare them with the originals. For a byte-for-byte check, compare `Get-FileHash` in Windows PowerShell with `shasum -a 256` on the Mac for each file. Leave the desktop idle for at least a minute and check that the connection stays open.

Keep enough space free for the selection on the staging volume. Changing the clipboard or disconnecting cancels pending transfers and removes the temporary files. An interrupted transfer does not publish a partial selection. If you used 0.3.1, check your earlier copies against the originals. They can contain zeros even when their file sizes look correct. The current Windows-to-Mac implementation accepts up to 128 items including directories, 32 path components, 8 GiB per file and 16 GiB total. Files need a known length. Both directions use relative names of up to 259 UTF-16 units.

The link carries file contents and relative names. It does not preserve all filesystem metadata. Use ordinary files with names valid on both systems. Symbolic links are skipped. Only paste files from sources you trust. To remove the staging location, disconnect, remove the `transfer-dir` setting and inspect the directory for leftovers before deleting it. The uninstaller removes the setting and leaves the external directory alone.

## Change the RDP password

From SSH or a local Mac console, run the following. Enter the Mac administrator password at the sudo prompt if asked. Type the new, separate RDP password twice when prompted. Use at least nine characters and at most 4,095 UTF-8 bytes on one line. Input stays hidden. The restart disconnects any active RDP session. It leaves your Mac login password, display settings and certificate intact.

```sh
sudo '/Library/Application Support/UltraRDP/configure.sh' password &&
  sudo launchctl kickstart -k system/local.ultrardp.broker
```

Or use Windows PowerShell with your own Mac account and host name.

```powershell
ssh -t operator@mac-host.local "sudo '/Library/Application Support/UltraRDP/configure.sh' password && sudo launchctl kickstart -k system/local.ultrardp.broker"
```

Reconnect using the new RDP password. If Windows saved the previous password, edit or remove the matching TERMSRV entry in Credential Manager.

## Choose a display size

In the default `auto` mode, edit these lines in your Windows `.rdp` profile and reconnect. The supplied profile starts at 1920 × 1080.

```text
desktopwidth:i:2560
desktopheight:i:1440
```

The size is negotiated once per connection and survives the transition from login to desktop. Dragging the window border does not change the remote resolution. Use even dimensions of at least 800 × 600, no more than 4096 pixels on either edge and at most 8,847,360 pixels total. The client request rounds odd edges down by one pixel for H.264. If a size fails, reconnect with the supplied profile dimensions.

To lock the size on the Mac, run the following through SSH or a local console. Substitute `auto` for `2560x1440` to return control to the client. The broker restart disconnects RDP.

```sh
sudo '/Library/Application Support/UltraRDP/configure.sh' resolution 2560x1440 &&
  sudo launchctl kickstart -k system/local.ultrardp.broker
```

## 5. Diagnose or remove

Configuration lives in `/Library/Application Support/UltraRDP/server.conf`. Its lines are the short name, IPv4 address, port and optional display mode. Three-line files from 0.1.0 default to `auto`. Leave the account name unchanged after installation since ownership and the desktop agent depend on it. To change an address or port use `sudoedit` on this file and restart. Keep it owned by root with mode 0644.

```sh
systemextensionsctl list
sudo launchctl print system/local.ultrardp.broker
sudo launchctl print system/local.ultrardp.driver
sudo tail -n 20 "/Library/Application Support/UltraRDP/"{broker,driver,login,desktop}.log
```

| Symptom | What to check |
| --- | --- |
| No listener | Confirm the reserved address, firewall, password file permissions and broker log. A bind failure before DHCP completes can clear on the next launchd retry. |
| No picture or control | Check both privacy grants for the installed app, the driver state and login log. The login picture waits for both devices. The worker retries stalled startup. |
| Frozen after inactivity | Follow the [display wake check](#check-display-sleep-recovery) before reconnecting. |
| No sound after sign-in | Check the profile's playback setting, Windows volume mixer, output device and the Mac's Screen & System Audio Recording grant for UltraRDP. |
| Paste does nothing | Enable Clipboard in the Windows profile, reconnect and copy fresh plain text after the desktop appears. Check any macOS paste prompt and client policy. |
| Black screen on reconnect | Close the client fully and reconnect. Automatic blank-screen recovery is off because zero rendering times sometimes disconnected a working client. |
| Authentication temporarily blocked | Stop probing the port and wait for the lockout to expire. Incomplete handshakes count towards it. |
| Failed installation | Review the error. Use the matching uninstaller before retrying. It checks the receipt and refuses an unrelated installation. |

The four jobs are `local.ultrardp.broker` and `local.ultrardp.driver` under `/Library/LaunchDaemons`, plus `local.ultrardp.login` and `local.ultrardp.desktop` under `/Library/LaunchAgents`. The network process runs as `_ultrardp`. The login worker and driver run as root. The desktop runs as the selected user. The helper lives at `/Library/PrivilegedHelperTools/macrdp-vhid`. The state directory contains the private credential, generated certificate, key, sockets, receipt and logs. Check log sizes during extended use.

To remove UltraRDP, switch to a local console or SSH and run `sudo ./uninstall.sh` from the extracted release. This stops remote access and removes the app, helper, jobs, service account and private state, including credentials. Revoke the macOS privacy grants and remove the Windows profile. The driver stays installed.

Only if no other software uses the driver, run the vendor's deactivation script as the console user. Approve removal and restart if prompted.

```sh
cd '/Library/Application Support/org.pqrs/Karabiner-DriverKit-VirtualHIDDevice/scripts/uninstall'
/bin/bash deactivate_driver.sh
systemextensionsctl list
```

After confirming deactivation, return to the same directory and run `sudo /bin/bash remove_files.sh` and `sudo pkgutil --forget org.pqrs.Karabiner-DriverKit-VirtualHIDDevice`. These are separate vendor components. Never manually delete macOS-managed system extensions.
