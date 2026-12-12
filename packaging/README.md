# packaging/

Everything needed to turn the workspace into installable artefacts, for Linux
(primary), macOS and Windows. No file here contains a machine-specific path:
paths are resolved at install time from `$HOME`, `%LOCALAPPDATA%` or the prefix
you pass in.

User-facing instructions live in [../docs/INSTALL.md](../docs/INSTALL.md); the
desktop-adaptation matrix is in [../docs/LINUX.md](../docs/LINUX.md).

---

## Index

| Path | What it is |
| --- | --- |
| `linux/tide.service` | systemd **user** unit: `tided` at `%h/.local/bin/tided`, restarts on failure, hardened but download-safe |
| `linux/tide.desktop` | launcher; `x-scheme-handler/tide`, `Network;FileTransfer;`, `StartupNotify`, `TryExec=tide-gui` |
| `linux/tide-autostart.desktop` | XDG autostart entry for sessions without a systemd user manager |
| `linux/tide-mime.xml` | shared-mime-info types: `x-scheme-handler/tide`, `application/x-tide` (`.tide` lists) |
| `linux/tide.svg` | 256×256 orange icon (download arrow into three waves); used by the desktop entry, the packages and the AppImage |
| `linux/install.sh` | POSIX `sh` per-user installer/uninstaller: `--prefix`, `--bindir`, `--extension-id`, `--uninstall`, `--purge`, `--dry-run` |
| `linux/tide.spec` | RPM spec (Fedora/RHEL): binaries, unit, desktop, icon, MIME, scriptlets |
| `linux/PKGBUILD` | AUR-style Arch build from the git tag; `depends=('glibc')` only |
| `linux/tide.install` | pacman hook messages for the PKGBUILD (post_install/post_upgrade/post_remove) |
| `linux/build-appimage.sh` | builds `Tide.AppDir` (AppRun, desktop, icon) and calls `appimagetool` |
| `linux/deb/build-deb.sh` | builds a `.deb`; uses `dpkg-deb`, falls back to `ar`+`tar` |
| `linux/deb/DEBIAN/control.in` | control template (`@VERSION@`, `@ARCH@`, `@INSTALLED_SIZE@`, `@DEPENDS@`) |
| `linux/deb/DEBIAN/{postinst,prerm,postrm}` | maintainer scripts: refresh MIME/desktop caches, never touch user data |
| `linux/deb/copyright` | DEP-5 copyright file installed to `/usr/share/doc/tide/` |
| `macos/Info.plist` | bundle metadata: `dev.tide.app`, macOS 11.0, HiDPI, `tide` URL scheme, `.tide` documents |
| `macos/dev.tide.daemon.plist` | launchd user agent: `RunAtLoad`, restart on crash, logs in `~/Library/Logs/Tide/` |
| `macos/build-app.sh` | assembles `Tide.app`, lipos universal builds, ad-hoc codesigns, optional `--install-agent` |
| `windows/tide.iss` | Inno Setup 6.3+ script: per-user install, autostart task, native-host registration, clean uninstall |
| `windows/install.ps1` | PowerShell 5.1 fallback installer (no Inno needed): `-Uninstall`, `-Purge` |
| `windows/native-messaging-layout.txt` | the registry keys / manifest paths both Windows installers use |
| `scripts/build-release.sh` | `cargo build --release` helper; `--gui`, `--musl`, `--target`, prints `du -h` sizes |
| `scripts/dev-setup.sh` | repo-local Rust toolchain in `.toolchain/` + cross targets, idempotent |

---

## Building each artefact

```sh
# binaries first; everything else consumes them
packaging/scripts/build-release.sh --gui

# Linux: per-user install (no root), also wires the browser host
packaging/linux/install.sh --extension-id <id>

# Debian/Ubuntu
packaging/linux/deb/build-deb.sh                    # -> target/deb/tide_<ver>_<arch>.deb

# Fedora/RHEL
git archive --prefix=tide-0.4.0/ -o ~/rpmbuild/SOURCES/tide-0.4.0.tar.gz HEAD
rpmbuild -ba packaging/linux/tide.spec

# Arch (from a scratch directory, makepkg builds in $PWD)
mkdir -p ~/build/tide && cp packaging/linux/{PKGBUILD,tide.install} ~/build/tide/
cd ~/build/tide && makepkg -si

# AppImage
packaging/linux/build-appimage.sh                   # -> target/appimage/Tide-<ver>-<arch>.AppImage

# macOS
packaging/macos/build-app.sh --universal            # -> target/macos/Tide.app

# Windows
iscc packaging\windows\tide.iss                     # -> target\windows\Tide-<ver>-windows-x64-setup.exe
```

Every script prints the path of what it produced. None of them install anything
outside an explicit prefix (or `%LOCALAPPDATA%` / `/Applications` when you ask
the macOS script to).

---

## Checks that are cheap to run in CI

```sh
sh -n   packaging/linux/install.sh
bash -n packaging/linux/build-appimage.sh packaging/linux/deb/build-deb.sh \
        packaging/linux/PKGBUILD packaging/macos/build-app.sh \
        packaging/scripts/build-release.sh packaging/scripts/dev-setup.sh
sh -n   packaging/linux/deb/DEBIAN/postinst packaging/linux/deb/DEBIAN/prerm \
        packaging/linux/deb/DEBIAN/postrm packaging/linux/tide.install

python3 -c "import xml.dom.minidom as m; m.parse('packaging/linux/tide.svg')"
python3 -c "import xml.dom.minidom as m; m.parse('packaging/linux/tide-mime.xml')"
python3 -c "import plistlib; plistlib.load(open('packaging/macos/Info.plist','rb'))"
python3 -c "import plistlib; plistlib.load(open('packaging/macos/dev.tide.daemon.plist','rb'))"

desktop-file-validate packaging/linux/tide.desktop
desktop-file-validate packaging/linux/tide-autostart.desktop
systemd-analyze --user verify packaging/linux/tide.service   # on a session bus

shellcheck packaging/linux/install.sh packaging/scripts/*.sh
```

The desktop files, MIME XML, SVG and both plists are checked by the above;
`tide.spec` and `tide.iss` need `rpmlint`/`iscc` respectively, which are only
available on the target platforms.

---

## Contract with the Rust crates

The packaging assumes these names and flags. Changing any of them means updating
this directory too.

| Assumption | Where it is used |
| --- | --- |
| binaries `tided`, `tide` (crate `tide-cli`), `tide-host`, `tide-gui` | every installer and the PKGBUILD/spec |
| `tide-host install --browser chrome|firefox|edge|brave|all --extension-id <id>` | `install.sh`, `tide.iss`, `install.ps1` |
| `tide-host uninstall --browser all` | `install.sh --uninstall`, `[UninstallRun]` in `tide.iss` |
| `tide ping`, `tide ls`, `tide add <url>` | docs and troubleshooting |
| daemon exits **0** when another instance owns the socket | `RestartPreventExitStatus=0` in `tide.service` |
| socket at `$XDG_RUNTIME_DIR/tide/tide.sock` (`%TMPDIR%` fallback), named pipe on Windows | docs, debugging |
| state `$XDG_DATA_HOME/tide`, config `$XDG_CONFIG_HOME/tide` | uninstall messages, `--purge` |
| `tided` finds `tide-host`/`tide-gui` as siblings of its own executable | macOS bundle layout, AppImage `AppDir/usr/bin` |
| GUI accepts a `tide://…` URL as its first argument and an `--add <url>` action | `tide.desktop`, `AppRun` |
| no stdout logging in `tide-host` (stdout is the protocol) | log paths in the launchd plist and docs |

If the CLI grows a `tide-gui --add` action or an `open` verb, the only file that
has to change is `linux/tide.desktop` (`[Desktop Action NewDownload]`).
