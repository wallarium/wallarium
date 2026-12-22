# Third-party notices

Wallarium is licensed under GPL-3.0-or-later (see [`LICENSE`](LICENSE)). It includes or
uses the third-party material listed below, each under its own licence.

## Chromium Embedded Framework (CEF) bindings

- Location: `crates/wlr-web/src/cef/generated.rs` (bindings generated from the CEF C API
  headers); licence text: `crates/wlr-web/tools/cef135/CEF-LICENSE.txt`.
- Licence: BSD-3-Clause. Copyright (c) 2008-2020 Marshall A. Greenblatt. Portions
  Copyright (c) 2006-2009 Google Inc.
- The CEF runtime (`libcef.so` and its resources) is not part of this repository. It is
  installed separately (for example by the `packaging/aur/wallarium-cef135-bin` recipe)
  together with its own `LICENSE.txt` (BSD-3-Clause) and Chromium `CREDITS.html`.

## DejaVu Sans font

- Location: `fixtures/fonts/dejavu-sans/DejaVuSans.ttf` (test fixture, unmodified).
- Licence: Bitstream Vera Fonts licence with the Arev Fonts additions; DejaVu changes are
  in the public domain. The full notice is in `fixtures/fonts/dejavu-sans/LICENSE`.
- The reference images in `fixtures/scenes/text-proof/reference/` are renderings of this font.

## Feather icon

- Location: `crates/wlr-gui/ui/icons/settings.svg` (based on the Feather "settings" icon,
  https://feathericons.com).
- Licence: MIT.

```text
The MIT License (MIT)

Copyright (c) 2013-2023 Cole Bemis

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Font Awesome icon

- Location: the warning icon embedded in the documentation of
  `vendor/libpulse-binding/src/lib.rs` ("exclamation-triangle" from Font Awesome Free).
- Licence: CC BY 4.0, Fonticons, Inc. (https://fontawesome.com/license/free).

## Hyprland lock notification protocol

- Location: `crates/wlr-platform/protocols/hyprland-lock-notify-v1.xml` (unmodified, from
  https://github.com/hyprwm/hyprland-protocols); its client code is generated at build time.
- Licence: BSD-3-Clause.

```text
Copyright © 2025 Maximilian Seidler
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its
   contributors may be used to endorse or promote products derived from
   this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

## libpulse-binding

- Location: `vendor/libpulse-binding/` (vendored copy of the `libpulse-binding` 2.30.1
  crate with a local patch described in `vendor/libpulse-binding/PROVENANCE.md`).
- Licence: MIT OR Apache-2.0, Copyright 2017 Lyndon Brown; texts in
  `vendor/libpulse-binding/LICENSE-MIT` and `vendor/libpulse-binding/LICENSE-APACHE`.
- Its author notes that portions of its documentation are taken from the PulseAudio C
  headers (LGPL-2.1-or-later).

## Slint

- Used by the GUI (`crates/wlr-gui`) under the Slint Royalty-free Desktop, Mobile, and Web
  Applications License 2.0: `crates/wlr-gui/data/licenses/Slint-Royalty-free-2.0.md`.
  The required attribution is shown by the `AboutSlint` widget in the GUI settings.

## ksni

- Used by the tray (`crates/wlr-gui`) under the Unlicense:
  `crates/wlr-gui/data/licenses/ksni-UNLICENSE.txt`.

## Other Rust crates

All Rust dependencies are listed in `Cargo.lock` and are used under their own licences.
The accepted set (permissive licences plus explicit per-crate exceptions) is enforced by
`deny.toml` (`cargo deny check licenses`). The release archive and the packages made from it carry the
licence texts of the crates and of the Rust standard library: `Rust-crates.txt` and
`Rust-standard-library.html` (`share/licenses/` in the archive), written by
`tools/crate_licenses.py`. Notices that crates omit for code they took from elsewhere (Chromium,
Flutter, gaussianiir, rustc-hash) are kept in `tools/crate_notices/` and are part of the same file.

## System libraries

FFmpeg, PulseAudio (`libpulse`), the Vulkan loader and drivers, Wayland, X11/XCB,
Fontconfig, xkbcommon, EGL/OpenGL and other system libraries are not bundled with
Wallarium. They are used from the host system under their own licences. On Linux,
the hardware decode helper `wlr-video-hwdec` is compiled against FFmpeg and Vulkan headers and
loads the system's `libavformat`, `libavcodec`, `libavutil` and `libvulkan` at run time
(`WLR_VIDEO_BUILD_VAAPI=0` disables it); its use of them is also subject to the licence of
that FFmpeg build. The other Wallarium binaries do not load FFmpeg; they run the `ffmpeg` and `ffprobe`
programs as separate processes.
