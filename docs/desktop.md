# Desktop shell (`apps/desktop`)

A Tauri 2 application named Verre (`io.github.eveningstudy.verre`). The shell owns the
window, the tray icon and single-instance behaviour; the Verre core serves the
UI over `http://127.0.0.1:<port>` and the window loads that URL. There is no
JavaScript frontend of its own — `frontend/` is only a placeholder page shown
before the core URL is known or when the core fails to start.

## Data folder

Verre keeps what it writes in `~/.verre` (`%USERPROFILE%\.verre` on Windows).
The agents keep their own sessions in their own folders (`~/.claude`,
`~/.codex`, ...), which Verre never moves.

**Settings → Storage** lists the folders Verre uses and the space each takes.
Most of it usually goes to two of them, and both can be moved there:

- **Quick chats**: new quick chats are created in the folder you choose. Quick
  chats started earlier stay in their folder and can still be continued,
  because each agent continues a session in the folder it started in. Their
  folder is listed as **Earlier quick chats**.
- **Voice models**: the installed models move to the folder you choose.

Choose an empty or new folder. The reset button next to **Change…** returns to
the default folder inside `~/.verre`.

### Move the whole data folder (Windows)

The rest of the folder holds settings, the search index and logs. To move it
too, point the `VERRE_HOME` environment variable at another folder:

1. Quit Verre from its tray icon. Closing the window can leave it running in the tray.
2. Move the `.verre` folder from your user folder to a folder that only Verre
   uses, for example `D:\VerreData`. Skip this to start with empty settings and
   history. A folder inside the install location, such as
   `D:\Software\Verre\userdata`, also works: the uninstaller only removes the
   files it installed.
3. Set the user environment variable `VERRE_HOME` to the full path of that
   folder: run `setx VERRE_HOME "D:\VerreData"`, or use **Edit environment
   variables for your account** in Windows search (type the path without quotes).
4. Start Verre and check **Verre data** in **Settings → Storage**.

The installed app shows notifications and starts at sign-in, and `verre serve` uses the same folder.

Quick chats kept in the data folder can only be continued from their original
folder after such a move. To keep continuing them, leave a link at the old
place instead of setting `VERRE_HOME` in step 3:

```bat
mklink /J "%USERPROFILE%\.verre" "D:\VerreData"
```

### macOS and Linux

`VERRE_HOME` applies to `verre serve` and to the app when it is started from a
shell, but apps opened from the Dock, Finder or a desktop launcher do not see
shell variables. Move the folder and leave a symbolic link instead:

```sh
mv ~/.verre /Volumes/Data/Verre && ln -s /Volumes/Data/Verre ~/.verre
```

### Removing the data

On Windows, ticking **Delete the application data** in the uninstaller also
removes the data folder: the `VERRE_HOME` folder and `%USERPROFILE%\.verre`. A
folder is removed only when everything in it is something Verre creates;
otherwise the uninstaller leaves it and names it in a message. Links inside it,
such as junctions an agent created in a quick chat, are removed without
touching what they point to. Folders chosen in
**Settings → Storage** are left in place; delete them yourself. On macOS and
Linux, delete the data folder yourself after removing the app.

## Run in development

Run `cargo run -p verre-desktop` from the workspace root to start the
embedded core and the desktop window. To point the shell at an existing
development server, set `VERRE_DESKTOP_URL`:

```sh
VERRE_DESKTOP_URL=http://127.0.0.1:8080 cargo run -p verre-desktop
```

With the embedded core, turn on **Keep running when the window closes** under
**Settings → General → Running in the background**. The setting takes effect immediately and is saved
as `closeToTray` in the Verre data directory's `config.json`. **Start at sign-in**
next to it registers a login entry for the current user that launches the binary
with `--autostart` (Windows `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`,
macOS `~/Library/LaunchAgents/Verre.plist`, Linux `~/.config/autostart/Verre.desktop`;
the entry is named `Verre`, which the Windows uninstaller also removes). Such a launch
creates the window hidden, so Verre waits in the tray. The switch reads the system's
entry each time, so removing it in Task Manager or System Settings shows up as off.
The tray's **Open Verre** action restores the window, and **Quit** stops the core
and exits the application. On macOS, opening Verre again from the Dock also
restores its window while the core continues running. The window closes
normally in development URL mode.

Useful knobs while developing:

- `CARGO_TARGET_DIR=target/desktop` keeps this heavy dependency tree out of
  the default `target/` dir.
- Second launch of the binary focuses the existing window (single instance).
- `--new-instance`, `VERRE_MULTI_INSTANCE=1`, or a different executable name
  allows a separate window. Use a different `VERRE_HOME` for each embedded core.
- Links outside the core's origin open in the system browser.

## Build

From `apps/desktop` (the Tauri CLI finds `src-tauri/` automatically):

```sh
pnpm dlx @tauri-apps/cli build
```

or `cargo build --release -p verre-desktop` for just the binary without
bundling. Bundle targets come from the per-platform config files
(`tauri.windows.conf.json`, `tauri.macos.conf.json`, `tauri.linux.conf.json`):
NSIS on Windows, `.app` + `.dmg` on macOS, AppImage + deb on Linux.

### Windows

- MSVC toolchain (`rustup target add x86_64-pc-windows-msvc`) and the WebView2
  runtime (present on Windows 11; the NSIS installer bootstraps it).
- Output: `src-tauri/target/desktop/release/bundle/nsis/Verre_*.exe`.

### macOS

- `xcode-select --install` for the toolchain; nothing else is needed.
- Output: `bundle/macos/Verre.app` and `bundle/dmg/Verre_*.dmg`.

### Linux

Debian/Ubuntu packages needed before building:

```sh
sudo apt update
sudo apt install -y \
  build-essential curl wget file libssl-dev \
  libwebkit2gtk-4.1-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev \
  libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev libxdo-dev \
  patchelf
```

`patchelf` is used by the AppImage bundler; `fuse`/`libfuse2` is needed to run
the resulting AppImage on distros without FUSE 3.

The Linux release workflow builds on Ubuntu 24.04 and launches the resulting AppImage before uploading it. To check the native window, Python ACP handshake, default file opener, and listener shutdown, run:

```sh
APPIMAGE_EXTRACT_AND_RUN=1 xvfb-run -a node .github/scripts/smoke-appimage.mjs path/to/Verre.AppImage
```

## GitHub release

After pushing a version tag, start the release workflow from `main` with
`gh workflow run release.yml --ref main -f tag=<tag>`. It checks out that tag
for verification and packaging. The platform jobs reuse dependency caches
across releases. The workflow attaches the installers only after verification
and every package job pass, then leaves the release as a draft for publication.

## Icons

`apps/desktop/icon.svg` is the source. Regenerate the set after changing it:

```sh
pnpm dlx @resvg/resvg-js-cli --fit-width 1024 icon.svg icon.png
pnpm dlx @tauri-apps/cli icon icon.png -o src-tauri/icons
```
