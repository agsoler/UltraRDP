# UltraRDP

**One Windows Remote Desktop window from Mac login to desktop.** A personal fork of [macrdp](https://github.com/clintcan/macrdp) for a headless Apple silicon Mac on a trusted LAN.

[Download the release](https://github.com/agsoler/UltraRDP/releases/tag/ultrardp-0.3.5) · [Deployment and removal](https://github.com/agsoler/UltraRDP/blob/ultrardp-0.3.5/packaging/ultrardp/DEPLOY.md) · [Original macrdp documentation](https://github.com/agsoler/UltraRDP/blob/ultrardp/README.macrdp.md)

> **Shared as-is, without warranty or public support.** You're welcome to use, modify and redistribute it under the licences below. I built it for my own machine. Your mileage may vary. There is no update schedule, compatibility promise or commitment to review issues or patches.

## What it does

A dedicated, unprivileged process owns the TLS/NLA connection and H.264 stream. A login-window worker supplies the picture and controls a virtual keyboard and mouse through the signed Karabiner driver. At sign-in, that worker exits and a user process takes over the same connection. The client may briefly go dark during the switch.

| Setting | This release |
| --- | --- |
| Client | Windows Remote Desktop Connection (mstsc), H.264 capable |
| Display | The client chooses a size at connect time. The template requests 1920 × 1080. A server override can fix the size. |
| Network | One explicit private IPv4 address, same /24 clients only, TCP 3393 by default |
| Identity | One local Mac account. A separate RDP password protects the connection. |
| At login | Display, pointer and keyboard. Audio and clipboard sharing start after sign-in. |
| Desktop audio | Play Mac system sound on Windows. Microphone forwarding is disabled. |
| Clipboard | Copy Unicode text, files and folders in either direction. Windows-to-Mac files require a [private staging directory](https://github.com/agsoler/UltraRDP/blob/ultrardp-0.3.5/packaging/ultrardp/DEPLOY.md#file-copy-and-paste). Copying a file or folder in Windows starts the transfer immediately, even if you never paste. Image files work as files. Raw clipboard images, rich text and drive redirection are disabled. |

**Tested on one headless Mac Studio running macOS 27.2.** UltraRDP 0.3.3 kept the same Windows Remote Desktop window open from the first login after a reboot through to the desktop. We also unlocked the Mac in that session and from a new connection to the locked desktop. See the [test procedure and known limitation](https://github.com/agsoler/UltraRDP/blob/ultrardp-0.3.5/packaging/ultrardp/DEPLOY.md#check-lock-and-unlock).

**This installs privileged software.** The installer writes your account, IP and port to a local configuration file. The app and helper are ad hoc signed. The driver is the original vendor package. Keep independent recovery access. FileVault preboot unlock is outside the scope of this server.

**Display sleep.** If the Mac's display sleeps while you are connected, move the pointer or press Shift in the RDP window. UltraRDP 0.3.4 requests a wake and refreshes the H.264 picture when capture resumes. A locked Mac still requires your Mac password. [Check recovery in the same window](https://github.com/agsoler/UltraRDP/blob/ultrardp-0.3.5/packaging/ultrardp/DEPLOY.md#check-display-sleep-recovery).

**Static desktops.** A still picture can look like a stalled video stream. The installer keeps the separate automatic blank-screen reset disabled. If a new connection stays blank, close the client window and reconnect.

## Change settings

**Upgrading?** Keep your existing Windows profile. UltraRDP 0.3.5 lowers the RDP password minimum to nine characters and names the Broker, Login and Desktop jobs in macOS Background App Activity. If an older profile has sound and clipboard disabled, set `audiomode:i:0` and `redirectclipboard:i:1` in your `.rdp` file and reconnect. [Configure and test sound and clipboard sharing](https://github.com/agsoler/UltraRDP/blob/ultrardp-0.3.5/packaging/ultrardp/DEPLOY.md#sound-and-clipboard).

Edit `desktopwidth` and `desktopheight` in the Windows `.rdp` file and reconnect. The size stays constant from login through the desktop. To change the separate RDP password on the Mac, run `sudo "/Library/Application Support/UltraRDP/configure.sh" password` and restart the broker from SSH or a local console. See [password and display instructions](https://github.com/agsoler/UltraRDP/blob/ultrardp-0.3.5/packaging/ultrardp/DEPLOY.md#change-the-rdp-password).

## Build from source

Use Apple silicon, a current Apple developer toolchain with Swift and C++23, Git, CMake and Rust. The release was built with Rust 1.95.0, CMake 3.31.6 and the macOS 27.2 SDK, targeting macOS 15 or newer. Older macOS versions have not been tested. Run these commands at the repository root in a new checkout. The helper fetches pinned Karabiner sources.

```sh
export MACOSX_DEPLOYMENT_TARGET=15.0
export CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
export CARGO_PROFILE_RELEASE_DEBUG=0
export RUSTFLAGS="--remap-path-prefix=$HOME=/build/home --remap-path-prefix=$PWD=/build/src"
cargo test --locked --bin macrdp -- continuous:: login_window:: worker_damage clipboard:: audio:: file_promise h264::tests::
cargo build --locked --release --bin macrdp
bash packaging/macrdp-vhid/build.sh
bash packaging/ultrardp/package.sh
```

The output is `target/UltraRDP-0.3.5-arm64.zip` with a default Cargo target directory. Packaging expects a fresh output folder. The independent [driver package](https://github.com/pqrs-org/Karabiner-DriverKit-VirtualHIDDevice/blob/a6c894ee08af4a4d3502ff73377cd22f0f058655/dist/Karabiner-DriverKit-VirtualHIDDevice-8.9.0.pkg) is a separate release asset. The underlying executable still reports macrdp 0.15.0. Use the app bundle version to identify UltraRDP.

## Credit and licences

Based on [Clint Christopher Canada's macrdp 0.15.0](https://github.com/clintcan/macrdp/tree/v0.15.0). The HID code and helper derive from [ai4coo's pull request #334](https://github.com/clintcan/macrdp/pull/334). UltraRDP adds a persistent network process, separate console workers, local frame and input transport, device readiness checks and a deployment bundle. The upstream project does not support this fork.

The fork follows the upstream choice of [MIT](https://github.com/agsoler/UltraRDP/blob/ultrardp/LICENSE-MIT) or [Apache-2.0](https://github.com/agsoler/UltraRDP/blob/ultrardp/LICENSE-APACHE). Third-party components retain their own terms. See [licences and notices](https://github.com/agsoler/UltraRDP/tree/ultrardp/packaging/ultrardp/licenses) or the bundled `licenses` folder.
