# Cliptoo

![Cliptoo logo](assets/cliptoo-48.svg) Advanced clipboard manager for Linux KDE. Use your clip history as a library of things. Small footprint, fast performance.

![screen-1](assets/screen-1.webp) ![screen-2](assets/screen-2.webp) ![screen-3](assets/screen-3.webp) ![screen-4](assets/screen-4.webp) ![screen-5](assets/screen-5.webp)

## Features

### Performance

- **Persistent History:** SQLite FTS5 search with prefix matching.
- **Fast Search:** Real-time filtering with match highlighting.
- **Virtualized Scrolling:** only visible rows are rendered.
- **Deduplication:** SHA-256 hashing skips repeat copies.

### Clipboard & Paste

- **Capture:** text, rich text, HTML, images, and file paths.
- **Paste:** Enter pastes via an `evdev` virtual keyboard; optional plain-text mode.
- **Global Hotkey:** toggle the window via keyboard shortcut (default `Ctrl+Alt+Q`).
- **Action Shortcuts:** assign in-app keys to clip actions and Format transforms in Settings → Shortcuts.
- **Quick Paste:** hold Right Alt (default, configurable) and press `1`–`9`.
- **Clip control:** copy rules per app or content (`app(pattern)#transform`; `(pattern)#transform`; `app(N)` delete clip after specified seconds, 0 = never copy); optionally ignore password clips.

### Content

- **Filters:** text, links, images, colors, bookmarks, ++.
- **Images:** rich previews for all common image formats in the Preview window.
- **QR codes:** decode QR images via right-click; copy the text or open the URL.
- **Colors:** displays color swatch for all CSS formats.
- **URLs and Files:** fetched titles and favicons; file size, mtime, and type.
- **Tags:** `##`-prefixed search.
- **Code:** code clips preview in a monospace font.

### Organization & Tools

- **Bookmarks:** exempt from auto-cleanup.
- **Multi-select:** Ctrl+click, Shift+click, Ctrl+A to select; Enter, click, or the context menu pastes the selection joined into one payload; Delete removes it (double click safeguard).
- **Merge:** multi-select then Ctrl+M (or right-click → Merge selected) joins into one clip.
- **Reordering:** move clips up/down or top/bottom.
- **Transforms:** `upper`, `lower`, `camel`, `kebab`, `snake`, `trim`, `timestamp`, ++.
- **Send To:** send clips to configured external apps.

### Storage & Maintenance

- **Cleanup:** prune by age and/or count, clear caches, remove dead file clips, reclassify.
- **Backup:** manual JSON export/import, full history or bookmarks only.
- **Auto-backup**: real-time backup of bookmarks and / or text clips to local or remote directory.
- **Statistics:** DB size, clip count, bookmark count, copy/paste counts.

### Customisation

- Light/Dark/System theme, accent color, fonts, row padding, actions overlay opacity, hover preview size + delay.

### System Integration

- **Tray and autostart.**

---

## Install

Download [GitHub Latest Release](https://github.com/dcog989/Cliptoo/releases/latest):

| Platform        | Format                   | Install                                                                      |
| --------------- | ------------------------ | ---------------------------------------------------------------------------- |
| Linux           | AppImage                 | `chmod +x cliptoo-*-x86_64.AppImage && ./cliptoo-*-x86_64.AppImage`          |
| Debian / Ubuntu | `.deb`                   | `sudo apt install ./cliptoo_*_amd64.deb`                                     |
| Fedora / RHEL   | `.rpm`                   | `sudo dnf install ./cliptoo-*.x86_64.rpm`                                    |
| Arch / CachyOS  | `.pkg.tar.zst`           | `sudo pacman -U cliptoo-*.pkg.tar.zst`                                       |
| Arch / CachyOS  | `PKGBUILD` (local build) | `just package && sudo pacman -U .pkg/cliptoo-*.pkg.tar.zst`                  |
| Any             | source                   | `just install` (installs to `/usr/local`; see [requirements](#requirements)) |

> [!NOTE]
> The AppImage adds itself to the application menu, installs its icon, and repoints the entry when you move or rename it.

---

## Development

### Tech Stack

| Component       | Technology                                                |
| --------------- | --------------------------------------------------------- |
| Language        | Rust 2024                                                 |
| UI              | Slint (Qt 6)                                              |
| Clipboard       | `wl-clipboard-rs`, `wayland-client`, wlr/ext data-control |
| Storage         | SQLite + FTS5 (`rusqlite`)                                |
| Runtime         | Tokio                                                     |
| Images          | `image`, `resvg`, `jxl-oxide`, `rqrr`                     |
| Colour          | `palette`                                                 |
| D-Bus / portals | `ashpd`, `zbus`                                           |
| Tray / input    | Slint `SystemTrayIcon`, `evdev`                           |
| HTTP            | `reqwest` (rustls)                                        |

Data lives in `~/.local/share/Cliptoo/` (DB, images), config in `~/.config/Cliptoo/`, cache in `~/.cache/Cliptoo/`, logs in `~/.local/state/Cliptoo/Logs/`.

### Requirements

Wayland with KDE Plasma; `xdg-desktop-portal-kde` provides the global hotkey portal.

Building needs [just](https://github.com/casey/just) and Rust stable (2024 edition, [rustup](https://rustup.rs)) plus the Qt 6, Wayland, xkbcommon, fontconfig, and dav1d development headers, `clang`, and `mold`:

| Distro        | Command                                                                                                                                 |
| ------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| Debian/Ubuntu | `sudo apt install qt6-base-dev qt6-wayland libwayland-dev libxkbcommon-dev libfontconfig1-dev libdav1d-dev pkg-config clang mold`       |
| Fedora        | `sudo dnf install qt6-qtbase-devel qt6-qtwayland libwayland-devel libxkbcommon-devel fontconfig-devel dav1d-devel clang mold pkgconfig` |
| Arch          | `sudo pacman -S qt6-base qt6-wayland wayland wayland-protocols libxkbcommon fontconfig dav1d clang mold pkgconf`                        |

Local builds must use those linkers: set `linker = "clang"` and `rustflags = ["-C", "link-arg=-fuse-ld=mold"]` under `[target.x86_64-unknown-linux-gnu]` in `~/.cargo/config.toml`. CI passes the same values through `CARGO_TARGET_*`.

### Build & Run

```sh
git clone https://github.com/dcog989/cliptoo.git && cd cliptoo
```

Requires: `cargo install cargo-edit cargo-outdated cargo-sweep`

```sh
just                # Verify the repo: the same checks CI runs.
just build          # release binary
just format         # apply Rust and Slint formatting
just install        # Install to /usr/local, where a later `pacman -U` cannot conflict.
just run            # debug build and run
just update         # update to latest allowed versions

just sweep          # Remove build artifacts older than two weeks.
just clean          # Remove all build artifacts.
```

### Release

Releases use [Cocogitto](https://docs.cocogitto.io/) (`cargo install cocogitto` / `sudo pacman -S cocogitto`) and [Conventional Commits](https://www.conventionalcommits.org/), configured in `cog.toml`.

```sh
just release                  # bump version, sync manifests, write `CHANGELOG.md`, commit, tag, push
just release-version 1.23.4   # manual version
just changelog v1.23.4       # changelog for a tag
```

### Website

```sh
bun install                            # website build tools
just website                           # live site rendered from README.md
just website-build                     # static site in website/dist
```

---

## License

[GNU General Public License v3.0](LICENSE).
