## OpenAction Desktop Entry plugin

An OpenAction ([OpenDeck](https://github.com/nekename/OpenDeck) / [Tacto](https://tacto.rivul.us)) plugin for launching desktop applications on Linux

![Plugin showcase](actions.png)

#### Actions

- Launch App — launches the selected application
- Focus or Launch — focuses the application's existing window if it is running, otherwise launches it

#### Focus or Launch

The action matches windows against the selected desktop entry (`StartupWMClass`, the desktop file id, the `Exec` binary name — or a manual override set in the property inspector) and activates the best match. Pressing the key again while the app is focused cycles through its windows. If no window matches, the app is launched like the Launch App action.

Window activation is desktop-specific; the plugin picks the right mechanism at runtime:

| Environment | Mechanism | Notes |
| --- | --- | --- |
| Any X11 desktop (GNOME, KDE, XFCE, MATE, Cinnamon, i3, …) | EWMH (`_NET_ACTIVE_WINDOW`) | Full support |
| KDE Plasma Wayland (5.27+/6.x) | KWin scripting D-Bus API | Full support, nothing to install |
| GNOME Wayland | [Window Calls](https://extensions.gnome.org/extension/4724/window-calls/) or [Activate Window By Title](https://extensions.gnome.org/extension/5021/activate-window-by-title/) extension | Install one of the two for full support; without an extension GNOME's focus-stealing prevention only allows a "is ready" notification (XWayland apps can still be focused) |
| Sway | sway IPC | Full support |
| Hyprland | Hyprland IPC | Full support (hyprlang and Lua config modes) |
| niri | niri IPC | Full support |
| Wayfire, labwc, phoc, Mir and other wlroots compositors | `wlr-foreign-toplevel-management` | Full support where the compositor honors activation (river ≥ 0.4 ignores it) |
| COSMIC | `zcosmic-toplevel-management` | Full support |
| Anything else | — | Falls back to launching |

Known limitation: when OpenDeck itself runs inside a Flatpak sandbox, the focus backends (D-Bus, compositor sockets) are not reachable and the action degrades to launch-only; a native OpenDeck install is recommended.
