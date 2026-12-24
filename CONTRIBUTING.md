# Contributing to Wallarium

Thanks for helping! Bug reports and wallpaper reports go to
[issues](https://github.com/wallarium/wallarium/issues/new/choose); code and documentation come as
pull requests from a fork.

## Before your first pull request

Please read and accept the [Contributor License Agreement](CLA.md). You keep the copyright in
your work; the agreement lets the project ship Wallarium under the GPL and, if needed, under other
licenses (for example in the Mac App Store). To accept it, post this comment on your first pull
request; you only do this once:

> I have read the Contributor License Agreement and I agree to it.

## Building

You need:

- `git`, C and C++17 compilers, `pkg-config`, Python 3.11 or newer with venv, and [rustup](https://rustup.rs);
- the development files of PulseAudio, fontconfig and FFmpeg. On Debian and Ubuntu: `libpulse-dev`, `libfontconfig-dev`,
  `libavformat-dev`, `libavcodec-dev`, `libavutil-dev`. On Arch the regular packages have them;
- for decoding video on an NVIDIA card: FFmpeg 9 and the Vulkan headers (`vulkan-headers` on Arch, `libvulkan-dev` on Debian and Ubuntu).

```sh
git clone https://github.com/wallarium/wallarium.git
cd wallarium
tools/bootstrap
tools/dev cargo build --release --locked --workspace --bins
```

`tools/bootstrap` installs the Rust version of `rust-toolchain.toml`, and CMake and Ninja into `.local/`. It does not touch
system packages. `tools/dev` puts them on `PATH`. The programs land in `target/release/`.

**Try a wallpaper in a window,** without installing anything:

```sh
W=~/.local/share/Steam/steamapps/workshop/content/431960/1888636115
A=~/.local/share/Steam/steamapps/common/wallpaper_engine/assets
target/release/wallarium preview "$W" --assets "$A" \
  --shader-worker "$PWD/target/release/wlr-shader-worker" \
  --script-worker "$PWD/target/release/wlr-script-worker"
```

A video or a web page takes neither of the two workers. For a video in the folder `$V`, decoded on the graphics card:

```sh
target/release/wallarium preview "$V" --video-hwdec "$PWD/target/release/wlr-video-hwdec"
```

To use your build every day, see [installing a source build](docs/user/install-manual.md#installing-a-source-build).

## Checks

The tests need nextest once: `cargo install cargo-nextest --locked`.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo nextest run --workspace --all-features --locked
```

## Pull requests

- Base your branch on the current `main`.
- One change per pull request; describe what it changes and how you checked it.
- Run the [checks](#checks); for the tests, the crates you touched are enough (`cargo nextest run -p <crate>`). New behaviour
  comes with a test.
- User-visible changes update the documentation in `docs/user/` in English and Russian (a rough
  Russian text is fine, we will polish it).
- Commit messages are in English, in the imperative mood ("Fix…", "Add…").
- Platform ports (macOS, other desktops) are very welcome; say which system you tested on.
