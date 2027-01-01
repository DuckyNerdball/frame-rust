# Install Frame with Flatpak

You'll need [Flatpak](https://flatpak.org/setup/) and a Wayland desktop.
Flatpak support is experimental.

1. Download the `.flatpak` file from [GitHub Releases](https://github.com/aliumutidiz/frame-rust/releases).
2. Open the file with your software center and click **Install**.
3. Follow the steps for your desktop below, then open **frame-rust** from your app menu and choose a wallpaper.

## KDE Plasma 6

Run this command in a terminal to install the wallpaper plugin.

```sh
app=$(flatpak info --show-location io.github.frame_rust.Manager) &&
bash "$app/files/share/frame-rust/setup-plasma.sh"
```

Right-click the desktop, open **Desktop and Wallpaper** and select **Frame** on each screen.
If Frame is missing, check the [Plasma requirements](USER_GUIDE.md#kde-plasma-6).

## GNOME

If the Frame extension is missing from the **Extensions** app, run these commands
in a terminal, then log out and back in.

```sh
app=$(flatpak info --show-location io.github.frame_rust.Manager) &&
dir="${XDG_DATA_HOME:-$HOME/.local/share}/gnome-shell/extensions" &&
mkdir -p "$dir" && cp -Rn "$app/files/share/gnome-shell/extensions/frame-rust@zamiul-rashid.github.io" "$dir/"
```

Open **Extensions** and turn on **frame-rust wallpaper**.

On GNOME the Flatpak cannot see which program a window belongs to. Application rules do nothing
there, and **Pause while an app is in use** also pauses for the window of frame-rust.

## Hyprland and other layer-shell desktops

No extra setup is needed.
