<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/header-dark.png">
    <img alt="Snipping" src="docs/header-light.png" width="550">
  </picture>
</p>

<h3 align="center">Capture, annotate, pin and record the screen.</h3>

<p align="center">
  <a href="#features">Features</a> ·
  <a href="#download">Download</a> ·
  <a href="#build">Build</a> ·
  <a href="#files-and-settings">Files and settings</a> ·
  <a href="#licence">Licence</a>
</p>

Snipping is a fast screenshot and screen-recording tool for Windows.

## Features

- **Capture**: freeze the screen, pick a region, window or monitor, with a magnifier and colour picker. A second shortcut can capture the capture screen itself, for example to show the toolbar.
- **Annotate**: rectangle, ellipse, arrow, pen, highlighter, mosaic, text, numbered markers, eraser, undo and redo.
- **Save**: PNG, JPEG or WebP (lossless WebP too).
- **Pin**: keep an image on top of other windows; zoom, rotate, flip, change opacity, copy or save the pinned image.
- **Record**: record a region as GIF, animated WebP or MP4 (H.264). Set the frame rate, size, quality, mouse pointer, countdown and maximum length on the recorder bar or in Settings.
- **Privacy**: cover the desktop, the taskbar or chosen apps with a solid colour in captures and recordings, set in Settings > Privacy. Snipping normally captures windows individually. If that fails, it copies the screen area into memory and masks it there. If the settings file is unreadable or has invalid privacy entries, capture pauses until the settings can be read safely. If the mask cannot be drawn, Snipping cancels the screenshot or skips that recording frame. Windows may draw a yellow border while this runs unless Settings > Privacy & security > Screenshot borders lets apps turn it off.
- **Convert**: convert many images at once. Reads PNG, JPEG, WebP, AVIF, JPEG XL, GIF, TIFF, BMP, ICO, HEIC/HEIF, JPEG 2000, PSD, SVG and camera RAW. Writes PNG, JPEG, WebP, GIF and ICO, including animated GIF and WebP. Keeps 16-bit and HDR detail in PNG and wide-gamut colour profiles in PNG, JPEG and WebP.
- **Explorer menu**: right-click pictures to convert, or the background of a folder to capture or record the screen.
- **Look**: dark, light or follow Windows.

Every action has a keyboard shortcut that can be changed or turned off in Settings > Hotkeys.

## Download

Get `Snipping-<version>-windows-x64.zip` from the Releases page, unzip the archive anywhere and run `Snipping.exe`. There is no installer.

## Build

Needs Windows 10 or 11, Rust 1.100 or newer and the MSVC build tools. The build script compiles the overlay shader to Direct3D bytecode with the D3DCompiler that ships with Windows and builds the shell icon index with MakePri from the Windows 10 SDK.

```
cargo build --release --locked
```

The program is `target/release/Snipping.exe`.

Cargo fetches [a pinned revision of `cosmic-text`](https://github.com/pop-os/cosmic-text/commit/f9a7e68750a19b0128723791143f7851954b8fa8) from GitHub on the first build. This revision lets text annotations and SVG rendering share `fontdb` 0.24.

## Explorer menu on Windows 11

Windows 11 only puts apps with a package identity in the new right-click menu. Snipping has no installer and therefore registers a small package that points at the folder of `Snipping.exe` (see `src/shell_pkg.rs`). The package is not signed, so Windows accepts the package only while Developer Mode is on (Settings > System > For developers). Without Developer Mode the entry is under "Show more options". Settings > General > Explorer menu switches the entry between Off, Modern and Classic.

## Files and settings

- Settings are in the `data` folder beside `Snipping.exe` (`data\config.txt`), or in a folder chosen in Settings. Only a chosen folder is remembered in `data\Snipping.location`; the default `data` folder needs no pointer, and moving the application folder therefore moves the settings too. Keep a chosen settings folder out of places other users can write to.
- Recordings stay in `%LOCALAPPDATA%\Snipping\tmp` until saved. If that folder is unavailable, recording cannot start. On startup, Snipping tries to recover interrupted recordings and move them to the save folder. It also checks the system temporary folder for recordings left by earlier versions. Discarding a recording or cancelling its save marks it for deletion. If the file is busy, Snipping retries deletion on startup. When neither the Pictures folder nor the user profile is available, the default save folder is `%LOCALAPPDATA%\Snipping\Saved`. If that location is also unavailable, choose a save folder. The old default of `%TEMP%\Snipping` resets to the current default on upgrade. Existing files stay in place. Choosing that temporary folder again explicitly keeps it selected.
- Files handed over by the Explorer menu pass through `%TEMP%\snipping-requests`.
- The Explorer menu adds entries under `HKCU\Software\Classes`. On Windows 11 with Developer Mode, the menu is a per-user package whose files are in `%LOCALAPPDATA%\Snipping\shellext`. Set the menu to Off before deleting Snipping.
- Start with Windows adds a `Snipping` value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.

Snipping keeps no logs and makes no network connections.

## Licence

Copyright (C) 2026 sriaro.

Snipping is free software under the GNU Affero General Public License, version 3 only (AGPL-3.0-only). See [LICENSE](LICENSE).

Snipping also carries an additional term under section 7(b) of the AGPL: whoever copies, modifies or distributes Snipping must keep the copyright notice and the author attribution "sriaro" in the source, the documentation and the legal notices, and must mark modified versions as modified. See [NOTICE](NOTICE).

Snipping links the codecs `heic`, `zenwebp` and `zenavif` (with `rav1d-safe`), which are available under AGPL-3.0-only or a commercial licence, so the whole program is under the AGPL. The parts of `zenwebp` inherited from `image-webp` are also covered by the MIT or Apache-2.0 licence. Camera RAW support uses the LGPL crates `imagepipe` and `rawloader` (`imagepipe` is built from a copy in `vendor/imagepipe`, modified on 2026-10-28: the manifest of the copy no longer enables the `image` crate's default features, and the source comments, tests, converter binary and README were removed; an unused test-image factory was removed on 2026-11-02; on 2026-11-29 the copy was reduced to the camera RAW path that Snipping runs, removing the pipeline cache, settings serialisation and hashing, file loading, non-RAW sources, 16-bit output, scaling and rotate-and-crop together with the dependencies they needed, and the remaining steps now change their buffers in place), and `zenavif-parse` is under MPL-2.0. All other dependencies use permissive licences such as MIT, Apache-2.0, BSD, Zlib or ISC. The notices of every linked package are in [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

This repository is the complete source code of the program.
