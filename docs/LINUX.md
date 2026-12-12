# Tide on Linux: desktop and window-manager notes

Tide is deliberately boring about the desktop. The daemon is headless and has
no UI dependencies at all; everything that touches the session lives in the
optional `tide-gui` and in the `.desktop`/MIME files. This page is the map of
what each environment gives us, what it does not, and what Tide falls back to.

If you only want to install, read [INSTALL.md](INSTALL.md). This document is for
people debugging tray icons, hotkeys, portals or sandboxed browsers.

---

## 1. What Tide actually integrates with

| Surface | Used by | Standard | Required? |
| --- | --- | --- | --- |
| StatusNotifierItem (SNI) over D-Bus | `tide-gui` tray icon | KDE/freedesktop SNI, aka AppIndicator | no |
| `org.freedesktop.Notifications` | completion notices | XDG desktop notifications | no |
| `xdg-desktop-portal` FileChooser | "choose download directory" | `org.freedesktop.portal.FileChooser` | no (GTK dialog fallback) |
| `xdg-desktop-portal` GlobalShortcuts | summon window | `org.freedesktop.portal.GlobalShortcuts` | no (no hotkeys without it) |
| `xdg-desktop-portal` OpenURI / Background | open finished file, autostart | XDG portals | no |
| XDG autostart | daemon at login | `~/.config/autostart/*.desktop` | no |
| systemd user unit | daemon at login | `systemd --user` | no |
| MIME + scheme handler | `tide://` links, `.tide` lists | shared-mime-info + `xdg-mime` | no |
| Unix socket | everything | `$XDG_RUNTIME_DIR/tide/tide.sock` | **yes** |

The one hard requirement is a writable `$XDG_RUNTIME_DIR` (or a fallback under
`$TMPDIR`): the daemon, CLI, GUI and browser host all find each other through
that socket. Nothing else on this page can stop a download from working.

`tide-gui` is built on winit and renders through Wayland (`libwayland`,
`xdg-shell`, `wp_fractional_scale_v1`, `xdg-activation`, optionally
`wlr-layer-shell`). It does **not** require X11 and does not link Xlib. Under
X11 sessions it runs through XWayland only if you start it with a GDK/XWayland
backend; the supported configuration is Wayland.

---

## 2. Desktop matrix

“Tray” = a StatusNotifierItem host is present out of the box. “Hotkeys” = the
compositor exposes `org.freedesktop.portal.GlobalShortcuts`, which is the only
portable way to bind a global shortcut on Wayland.

| Environment | Tray host | Autostart honoured | Hotkeys via portal | Notifications | Notes |
| --- | --- | --- | --- | --- | --- |
| GNOME 45+ | **no** by default | yes (XDG) | yes on GNOME 48+ | yes | Tray needs the *AppIndicator and KStatusNotifierItem Support* extension |
| KDE Plasma 5.27 / 6 | **yes** (native SNI) | yes (XDG + systemd) | yes (`GlobalShortcuts`) | yes | Best-supported desktop; KRunner can launch the CLI but Tide ships no runner plugin |
| XFCE 4.18+ | **yes** (Status Tray plugin) | yes (XDG) | no | yes (`xfce4-notifyd`) | Everything works; hotkeys via `xfce4-keyboard-settings` calling `tide`/`tide-gui` |
| Cinnamon 6 | **yes** (SNI) | yes (XDG) | no | yes | Tray icons may need “Panel → Applets → Tray” enabled |
| MATE 1.26+ | **yes** (SNI) | yes (XDG) | no | yes (`mate-notification-daemon`) | MATE < 1.24 is XEmbed-only, so SNI icons will not appear |
| sway | **no** (swaybar has no tray) | yes (XDG) | no | yes (`mako`, `swaync`) | Use `waybar`’s `tray` module, which is a real SNI host |
| Hyprland | **no** (no built-in bar) | yes (XDG) | no | yes (`mako`, `dunst`, `swaync`) | `waybar`/`quickshell` provide the tray host; `hyprctl` for window rules |
| niri | **no** | yes (XDG) | no | yes (`mako`, `swaync`) | `waybar` works; niri’s scrollable layout means “raise the window” is a focus request, not a position |
| i3 / X11 WMs | XEmbed only | yes (XDG) | n/a (X11 grabs work) | yes | i3bar cannot host SNI; use `stalonetray` or skip the tray |

“Autostart honoured” means `~/.config/autostart/*.desktop` is read at login.
`install.sh` writes `tide-autostart.desktop` there only when no systemd user
manager is reachable; with systemd the user unit is the better mechanism (it
also restarts on failure and logs to the journal).

---

## 3. What Tide does on each environment

| Feature | GNOME | KDE | XFCE/Cinnamon/MATE | sway/Hyprland/niri | Fallback when unsupported |
| --- | --- | --- | --- | --- | --- |
| Tray icon | extension only | native | native | waybar tray module | desktop notifications only |
| Completion notice | portal notifications | native | native | `mako`/`dunst` | badge in the window title |
| Start daemon at login | systemd user unit | systemd user unit | systemd user unit or XDG autostart | systemd user unit or XDG autostart | first request spawns it |
| `tide://` links | `xdg-mime` handler | same | same | same | paste the URL into `tide add` |
| "Open folder" | portal OpenURI | same | same | same | print the path on the CLI |
| Choose download dir | portal FileChooser | same | same | same | type the path; `settings_set` takes any path |
| Global hotkey | portal (GNOME 48+) | portal | none | none | tray menu / CLI |
| Window position on show | compositor decides | compositor decides | compositor decides | compositor decides | focus request via `xdg-activation` |

The GUI must **never** assume it can place its window at a given screen
coordinate. On Wayland there are no global coordinates; the compositor may
tile, float or scroll the window wherever it wants, and on tiling compositors
(niri, sway with `for_window … floating enable` absent) a “summon” is a focus
change. Tide asks for activation with an `xdg_activation_v1` token and accepts
whatever the compositor does with it.

---

## 4. X11 vs Wayland

Wayland removes a whole category of tricks that Windows/macOS download managers
use. This is what changes in practice:

| Capability | X11 | Wayland |
| --- | --- | --- |
| Read the clipboard in the background | yes (with a selection owner) | **no.** Passive reads are impossible; you need the `wlr-data-control` protocol (wlroots: sway, Hyprland, niri) or `ext-data-control-v1`, and GNOME/KDE do not expose either |
| Global hotkeys | X grab, works everywhere | only via `org.freedesktop.portal.GlobalShortcuts`; otherwise no hotkey at all |
| Move/raise a window | `XMoveWindow`, `XRaiseWindow` | not possible; `xdg_activation_v1` request plus compositor policy |
| Get global cursor position | yes | no |
| Screenshot of another window | yes | portal `Screenshot` only, and compositors may refuse |
| Enumerate windows | yes | no |
| Track the focused window (for clipboard-on-focus) | yes | no |
| Tray icons | XEmbed or SNI | SNI over D-Bus only (works fine) |
| File chooser | GTK/Qt dialog | still GTK/Qt, but under Flatpak it must go through the FileChooser portal |
| Fractional scaling | integer scale factors per output, blurry at 125% | `wp_fractional_scale_v1`; crisp at 125%/150% when the toolkit supports it |

Consequences for Tide:

* **Clipboard URL monitoring is off.** Tide does not watch the clipboard. On
  wlroots compositors a future opt-in could use `wlr-data-control`, but only
  while explicitly enabled, and it can never work on GNOME or KDE. Do not
  expect “copy a link and the download starts”.
* **No default hotkey.** The tray menu, the `tide://` scheme handler, the
  browser extension and `tide add` are the supported entry points. A global
  hotkey is available only where the GlobalShortcuts portal exists, and it is
  opt-in.
* **No “always on top” toggle.** It is a compositor decision.

---

## 5. Fractional scaling

Wayland clients get a buffer scale plus a fractional scale factor. `tide-gui`
should:

* honour `wp_fractional_scale_v1` when offered, and re-render at the new scale
  instead of scaling a cached buffer (otherwise text is blurry at 125%);
* never hard-code pixel sizes for icons: load the SVG at the requested size;
* treat a monitor change (dock/undock, scale changed) as a resize and rebuild
  its surface state.

Testing notes: GNOME needs `gsettings set org.gnome.mutter experimental-features
"['scale-monitor-framebuffer']"` for fractional scales; KDE has them in
*Display & Monitor → Scale*; sway uses `output <name> scale 1.25`; Hyprland uses
`monitor=,preferred,auto,1.25`. Under XWayland the client sees only integer
scales and will look soft at 125% — one more reason the GUI is Wayland-native.

---

## 6. systemd user units in a desktop session

The shipped `tide.service` is a **user** unit. Some consequences worth knowing:

* User units live in `systemd --user`, a per-login manager, not in PID 1. They
  cannot order against system targets: `network-online.target` is meaningless
  there, and even `After=network.target` is only a hint (the file says so).
  Tide tolerates a network that appears later — queued jobs simply wait.
* `systemctl --user` needs `DBUS_SESSION_BUS_ADDRESS` and
  `XDG_RUNTIME_DIR` to be set. From cron, a bare `ssh` command or a
  `sudo -u` shell these are missing and `systemctl --user` fails with “Failed
  to connect to bus”. Run `systemctl --user` from the session, or export both
  variables first.
* `loginctl enable-linger "$USER"` keeps the user manager (and therefore the
  daemon) alive after logout. That is what you want on a headless box that
  downloads overnight; on a laptop it means the daemon outlives the session, so
  leave it off unless you need it.
* Downstream packages do not enable the unit for you (Debian policy, Arch
  convention, Fedora convention). `systemctl --user enable --now tide.service`
  is an explicit user action.
* The unit stops with the session manager. `Restart=on-failure` plus
  `RestartPreventExitStatus=0` means “an already-running instance” (exit 0) is
  not treated as a crash — that is why starting the daemon twice is safe.

---

## 7. Flatpak and Snap

Short version: **do not sandbox the daemon, and do not expect native messaging
to work from a sandboxed browser.**

Tide’s architecture assumes that one process owns a Unix socket that other
processes in the same mount namespace can connect to, and that the browser can
`exec()` the native host at an absolute path. A sandbox breaks both halves:

* **Native messaging.** Chrome and Firefox launch the host as a child process
  and talk over stdin/stdout. Under Flatpak the browser sees a private
  filesystem: a manifest installed on the host is invisible, and even if it were
  visible the browser’s sandbox forbids executing a binary outside the runtime.
  Under Snap the same applies in strict confinement, where a third-party host
  must be provided by a `snap` interface that does not exist for Tide.
  Neither portal can proxy a stdio protocol.
* **The socket.** Flatpak gives each app a private `$XDG_RUNTIME_DIR` view.
  A Flatpak `tided` and a host `tide` would not see the same socket path even
  though both print `/run/user/1000/tide/tide.sock`. Snap behaves similarly.
* **Downloads.** A confined app may only write inside `~/Downloads` if the
  user granted `--filesystem=xdg-download`, and only to paths it was granted
  otherwise. “Download to `/mnt/nas`” silently fails.
* **Portals.** The FileChooser portal *does* work from a sandbox and is the one
  piece that behaves well (the user picks the file; the sandbox gets access).
  Notifications work too. Hotkeys work through GlobalShortcuts.

Recommended practice:

1. Install the browser **natively** (distro package, not Flatpak/Snap) and
   install Tide natively. This is the only configuration where the extension,
   the native host, the daemon and the CLI all see one another.
2. If you must keep a sandboxed browser, do not attempt native messaging:
   run Tide’s daemon and CLI outside the sandbox and drive it from a terminal or
   the desktop UI instead. A browser extension inside a sandbox needs a
   network-based bridge (localhost HTTP/WebSocket) which Tide does not ship and
   which would need its own authentication story — treat it as unsupported.
3. If you package Tide for Flatpak (GUI only, talking to an *unsandboxed*
   daemon, with `--filesystem=xdg-run/tide` or a socket passed through
   `--socket=session-bus`), document loudly that the daemon must be installed
   outside. Flathub’s guidelines also require that the app run with
   `--filesystem=host` access for downloads, which mostly defeats the sandbox.
4. Snap’s classic confinement would work, but classic snaps are not accepted
   into the store for this kind of application.

---

## 8. Quick diagnosis

| Symptom | Check |
| --- | --- |
| No tray icon on GNOME | install the AppIndicator/KStatusNotifierItem extension, then check that a watcher exists: `busctl --user list` should list `org.kde.StatusNotifierWatcher` |
| No tray icon on sway/Hyprland | is `waybar` running with a `tray` module? SNI needs a host, not just a bar |
| `tide` says `daemon_missing` | `command -v tided`, and `systemctl --user status tide` |
| Window never appears on a tiling compositor | the compositor swallowed the activation; check its focus/urgency policy (sway: `for_window [app_id="Tide"] floating enable`) |
| Hotkey does nothing | only the GlobalShortcuts portal can bind it; GNOME 48+/KDE have it, XFCE/sway/niri do not |
| Blurry UI at 125% | the compositor gave a fractional scale but the client rendered at 1x; check `WAYLAND_DEBUG=1` for `wp_fractional_scale_v1` |
| Clipboard monitoring “doesn’t work” | by design; see §4 |
| Browser extension can’t reach the daemon | is the browser a Flatpak/Snap? see §7; otherwise re-run `tide-host install` |
