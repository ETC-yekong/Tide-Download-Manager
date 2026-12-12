# Installing Tide

Tide ships as four small programs. You need the first three; the fourth is
optional.

| Binary | Role | Required |
| --- | --- | --- |
| `tided` | daemon: owns the queue, the socket and the downloads | yes |
| `tide` | CLI client (`ping`, `ls`, `add`, `pause`, `resume`, `remove`, …) | yes |
| `tide-host` | browser native-messaging host (`com.tide.dm`) | yes, for the extension |
| `tide-gui` | Wayland-native desktop UI / tray | optional |

Nothing here needs root. `tided` is an ordinary user process: no setuid bit, no
capabilities, no system-wide service. Per-user state lives in
`$XDG_DATA_HOME/tide`, configuration in `$XDG_CONFIG_HOME/tide` and the control
socket in `$XDG_RUNTIME_DIR/tide/tide.sock` (Linux) or a named pipe (Windows).

Platform floor: Linux with glibc ≥ 2.28 (or the static musl build), macOS 11
Big Sur, Windows 10/11 x86-64.

---

## Quick install (Linux, no root, recommended)

```sh
packaging/scripts/build-release.sh --gui      # binaries in target/release/
packaging/linux/install.sh --extension-id <browser-extension-id>
tide ping
```

`install.sh` copies the binaries into `~/.local`, installs the icon, the
desktop entry and the systemd **user** unit, enables and starts the daemon, and
registers the browser extension host. Re-running it is harmless: files are only
rewritten when they changed, and the daemon is only restarted when a binary
actually changed. Use `--prefix /usr/local` (as root, or with a writeable
prefix) for a system-wide install, and `--help` for every option.

---

## Arch Linux

The `PKGBUILD` in `packaging/linux` is AUR-shaped. For a local build, copy it
somewhere clean (makepkg writes into the directory it is run from) together
with its install script:

```sh
mkdir -p ~/build/tide && cd ~/build/tide
cp /path/to/Download-Manager/packaging/linux/{PKGBUILD,tide.install} .
makepkg -si
```

From the AUR, once published: `yay -S tide` (or `paru -S tide`).

After installing, start the daemon at login:

```sh
systemctl --user daemon-reload
systemctl --user enable --now tide.service
```

The package installs `/usr/bin/{tided,tide,tide-host,tide-gui}`,
`/usr/lib/systemd/user/tide.service`, the desktop entry, the hicolor icon and
`/usr/share/mime/packages/tide-mime.xml`. The `shared-mime-info` and
`desktop-file-utils` pacman hooks refresh the caches for you.

## Debian / Ubuntu

```sh
packaging/scripts/build-release.sh --gui
packaging/linux/deb/build-deb.sh                # -> target/deb/tide_<ver>_<arch>.deb
sudo apt install ./target/deb/tide_*_amd64.deb
systemctl --user daemon-reload
systemctl --user enable --now tide.service
```

`build-deb.sh` uses `dpkg-deb` when it exists and otherwise assembles the `ar`
archive by hand, so it also works on a machine without dpkg. Pass `--static`
for a musl build (drops the `libc6` dependency), `--arch arm64` when
cross-building, and `--no-gui` for a headless package.

The package installs into `/usr`, **not** into your home. Files are owned by
root; the daemon still runs as you.

## Fedora / RHEL

```sh
git archive --prefix=tide-0.4.0/ -o ~/rpmbuild/SOURCES/tide-0.4.0.tar.gz HEAD
rpmbuild -ba packaging/linux/tide.spec
sudo dnf install ~/rpmbuild/RPMS/x86_64/tide-0.4.0-1.*.rpm
systemctl --user daemon-reload && systemctl --user enable --now tide.service
```

The spec needs network access to fetch crates.io dependencies, which Fedora's
Koji builders do not have. For an official package use `rust2rpm`, or build
from a tarball that contains a populated `vendor/` directory and a
`.cargo/config.toml` that redirects to it.

## AppImage (any distribution)

```sh
packaging/scripts/build-release.sh --gui
packaging/linux/build-appimage.sh              # needs appimagetool
./target/appimage/Tide-0.0.2-x86_64.AppImage
```

`build-appimage.sh` assembles `Tide.AppDir` (binaries, `AppRun`, desktop entry,
icon) and calls `appimagetool`. Point it at a tool with
`--appimagetool /path/to/appimagetool` or `APPIMAGETOOL=...`; with
`--appdir-only` it stops after the AppDir, which is enough for testing.

**No FUSE?** Many containers and some minimal sessions cannot mount the
AppImage. Either extract and run:

```sh
./Tide-0.4.0-x86_64.AppImage --appimage-extract-and-run
# or
./Tide-0.4.0-x86_64.AppImage --appimage-extract
./squashfs-root/AppRun
```

The AppImage keeps no state inside its own bundle: downloads, settings and the
socket use the same XDG paths as a normal install. Native messaging does not
work from an AppImage-hosted browser (see [LINUX.md](LINUX.md)); install
`tide-host` natively for the extension.

## From source (tarball or git checkout)

```sh
packaging/scripts/dev-setup.sh                 # optional: repo-local toolchain
packaging/scripts/build-release.sh --gui
packaging/linux/install.sh --bindir target/release --prefix ~/.local
```

`dev-setup.sh` installs Rust into `.toolchain/` inside the repo (never into
`~/.cargo`), adds the cross targets used for `cargo check`, and prints the
three environment variables to export. `build-release.sh` uses it
automatically when present.

If you prefer to place files yourself, the layout `install.sh` produces is:

| File | Destination |
| --- | --- |
| `tided`, `tide`, `tide-host`, `tide-gui` | `~/.local/bin/` |
| `tide.svg` | `~/.local/share/icons/hicolor/scalable/apps/` |
| `tide.desktop` | `~/.local/share/applications/` |
| `tide-mime.xml` | `~/.local/share/mime/packages/` |
| `tide.service` | `~/.config/systemd/user/` |
| `tide-autostart.desktop` | `~/.config/autostart/` (only without systemd) |

After copying by hand, run `update-desktop-database ~/.local/share/applications`
and `update-mime-database ~/.local/share/mime` if those tools exist.

---

## Browser extension

The extension lives in `extension/` in this repository. Load it once per
browser, note the ID, then teach Tide about it:

```sh
tide-host install --browser all --extension-id <id>
```

`--browser` accepts `chrome`, `firefox`, `edge`, `brave` or `all`.
`tide-host` writes the manifests and the registry entries; you never need to
edit JSON by hand. `tide-host install --help` prints the exact locations it
writes on this platform.

**Chrome / Edge / Brave / Chromium.** Open `chrome://extensions` (or
`edge://extensions`), enable *Developer mode*, choose *Load unpacked* and select
`extension/`. The 32-character ID shown on the card (all `a`–`p`) is the
`--extension-id` value.

**Firefox.** Open `about:debugging#/runtime/this-firefox`, *Load Temporary
Add-on* and pick `extension/manifest.json`. For a permanent install the add-on
must be signed; the ID then comes from `browser_specific_settings.gecko.id`
(usually something like `tide@tide.dm`), and that is the value to pass to
`--extension-id`.

Manifest locations, for troubleshooting:

| Browser | Linux | macOS |
| --- | --- | --- |
| Chrome | `~/.config/google-chrome/NativeMessagingHosts/com.tide.dm.json` | `~/Library/Application Support/Google/Chrome/NativeMessagingHosts/com.tide.dm.json` |
| Chromium | `~/.config/chromium/NativeMessagingHosts/com.tide.dm.json` | `~/Library/Application Support/Chromium/NativeMessagingHosts/com.tide.dm.json` |
| Edge | `~/.config/microsoft-edge/NativeMessagingHosts/com.tide.dm.json` | `~/Library/Application Support/Microsoft Edge/NativeMessagingHosts/com.tide.dm.json` |
| Brave | `~/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.tide.dm.json` | `~/Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.tide.dm.json` |
| Firefox | `~/.mozilla/native-messaging-hosts/com.tide.dm.json` | `~/Library/Application Support/Mozilla/NativeMessagingHosts/com.tide.dm.json` |

On Windows the browsers read a registry key instead of a directory; see
`packaging/windows/native-messaging-layout.txt`.

After registering, restart the browser. The toolbar icon turns solid when the
host answers `ping`; if it stays dim, check `journalctl --user -u tide -f` (or
run `tide-host` by hand — it logs to stderr, never to stdout).

The `tide://` scheme is registered by the desktop entry and by `Info.plist`.
Any page may link to a `tide://…` URL; the desktop handler starts `tide-gui`
with the URL as its first argument and the GUI decides what the payload means.
Keep payloads short — they end up in a `.desktop` `Exec=` line.

---

## Autostart

There are three ways to have the daemon running, and they are equivalent:

1. **systemd user unit** (Linux, recommended):
   `systemctl --user enable --now tide.service`. Logs:
   `journalctl --user -u tide.service -f`. The unit restarts the daemon on
   failure and stops it at logout, which is what you want.
2. **XDG autostart** (Linux without a reachable systemd user manager): copy
   `tide-autostart.desktop` into `~/.config/autostart/`. `install.sh` does this
   automatically when it cannot reach a user manager.
3. **On demand**: do nothing. `tide`, `tide-gui` and `tide-host` all start the
   daemon themselves if it is not listening (see `crates/tide-ipc/src/spawn.rs`).
   The unit and the autostart entry only save you the first-request latency.

macOS and Windows: see below.

---

## Verifying the install

```sh
tide ping        # {"version": "...", "pid": ..., "protocol": 1, ...}
tide ls          # job list, empty right after install
tide add https://example.com/file.iso
```

| Symptom | Meaning | Fix |
| --- | --- | --- |
| error `daemon_missing` | no `tided` next to the binary or on `PATH` | use `--prefix`/`PATH`, or `systemctl --user start tide` |
| error `disconnected` | socket exists but nobody listens | stale socket; the next start cleans it up |
| `tide ping` hangs | socket path mismatch (`TIDE_SOCKET`) | check `echo "$XDG_RUNTIME_DIR"`, unset `TIDE_SOCKET` |
| extension never answers | native host not registered | rerun `tide-host install --browser all --extension-id <id>`, restart the browser |

The socket is `$XDG_RUNTIME_DIR/tide/tide.sock` (`0700` directory, `0600`
socket). If `XDG_RUNTIME_DIR` is unset, `tided` falls back to
`$TMPDIR/tide-<user>/tide.sock`; the CLI, GUI and host follow the same rule, so
all four always agree. Override with `TIDE_SOCKET=/some/path.sock` when
debugging.

---

## macOS

```sh
packaging/scripts/build-release.sh --gui             # or --target aarch64-apple-darwin
packaging/macos/build-app.sh --universal             # -> target/macos/Tide.app
cp -R target/macos/Tide.app /Applications/
open -a Tide
```

`build-app.sh` assembles `Contents/MacOS/{tided,tide,tide-host,tide-gui}` from
`Info.plist`, generates `Tide.icns` when `rsvg-convert`/`inkscape` and
`iconutil` are available, and ad-hoc signs the bundle (`codesign --force --deep
-s -`). With `--universal` it lipos both architectures together when both
targets are installed. For distribution, sign with a Developer ID
(`--sign "Developer ID Application: …"`) and notarise; Gatekeeper refuses
ad-hoc-signed bundles downloaded from the network, though a locally built one
is fine.

Because the bundle is signed ad-hoc, `xattr -dr com.apple.quarantine
/Applications/Tide.app` may be needed after copying it around manually.

The URL scheme `tide` is declared in `Info.plist`, so `tide://` links open the
GUI. The bundle is the GUI; `tided`, `tide` and `tide-host` sit next to it in
`Contents/MacOS/`, which is exactly where `tided`'s "sibling of the current
executable" lookup expects them.

Start the daemon at login with the launchd agent:

```sh
packaging/macos/build-app.sh --install-agent --app /Applications/Tide.app
```

That expands the `~/` paths in `dev.tide.daemon.plist` (launchd does not expand
`~` or `$HOME`), creates `~/Library/Logs/Tide/`, and bootstraps
`dev.tide.daemon`. Logs: `~/Library/Logs/Tide/tided.log`. Stop it with
`launchctl bootout gui/$(id -u) ~/Library/LaunchAgents/dev.tide.daemon.plist`.

For the browser extension on macOS, run the bundled host once:

```sh
/Applications/Tide.app/Contents/MacOS/tide-host install --browser all --extension-id <id>
```

## Windows

Build the binaries on Windows (or cross-check with
`cargo check --target x86_64-pc-windows-msvc`), then either

```powershell
iscc packaging\windows\tide.iss
# -> target\windows\Tide-<version>-windows-x64-setup.exe
```

or use the no-dependency fallback:

```powershell
# from an elevated-free PowerShell 5.1 window
.\packaging\windows\install.ps1 -ExtensionId <id>
```

The Inno installer is per-user (`%LOCALAPPDATA%\Programs\Tide`, no UAC), offers
the autostart entry and, on its extension page, takes the extension ID and runs
`tide-host install --browser all --extension-id <id>`. Uninstalling removes the
binaries, the Start Menu entry, the autostart value and the native-messaging
registry keys; user data in `%LOCALAPPDATA%\Tide` and `%APPDATA%\Tide` is kept.

`install.ps1` does the same things without Inno Setup: copies the binaries,
appends the install directory to the *user* `PATH` (new shells only), writes the
`HKCU\…\Run` value, writes the native-messaging manifests under
`%LOCALAPPDATA%\Tide\native-messaging\` plus the registry keys that point at
them, and creates a Start Menu shortcut. `-Uninstall` reverses all of it;
add `-Purge` to also delete `%LOCALAPPDATA%\Tide` and `%APPDATA%\Tide`.

SmartScreen will warn about an unsigned installer; that is expected for a build
you made yourself. See `packaging\windows\native-messaging-layout.txt` for the
registry keys.

---

## Uninstalling

| Installed with | Remove with |
| --- | --- |
| `packaging/linux/install.sh` | `packaging/linux/install.sh --uninstall` (add `--purge` for config/state) |
| Arch package | `sudo pacman -Rns tide` |
| Debian package | `sudo apt remove tide` (or `purge`) |
| RPM | `sudo dnf remove tide` |
| AppImage | delete the `.AppImage`; remove `~/.config/autostart/tide-autostart.desktop` if you added it |
| macOS | `rm -rf /Applications/Tide.app`, then `launchctl bootout gui/$(id -u) ~/Library/LaunchAgents/dev.tide.daemon.plist` and delete that plist |
| Windows (Inno) | *Settings → Apps → Tide → Uninstall* |
| Windows (script) | `.\packaging\windows\install.ps1 -Uninstall [-Purge]` |

None of the uninstallers delete your downloads. Configuration and history stay
in `~/.config/tide` and `~/.local/share/tide` (Linux), `~/Library/Application
Support/Tide` (macOS), `%APPDATA%\Tide` and `%LOCALAPPDATA%\Tide` (Windows)
unless you ask for them to be purged. On Linux you may also want to remove a
leftover `x-scheme-handler/tide` line from `~/.config/mimeapps.list` after a
per-user uninstall; browsers ignore associations whose `.desktop` file is gone.

---

## See also

* [LINUX.md](LINUX.md) — per-desktop integration, Wayland vs X11, Flatpak/Snap caveats.
* [IPC.md](IPC.md) — the daemon/CLI/extension protocol.
* `packaging/README.md` — what every packaging file does and how to build each artefact.
