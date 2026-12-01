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

## Pull requests

- Base your branch on the current `main`.
- One change per pull request; describe what it changes and how you checked it.
- Run `cargo fmt --all`, `cargo clippy --workspace --all-targets` and the tests of the crates you
  touched (`cargo test -p <crate>`). New behaviour comes with a test.
- User-visible changes update the documentation in `docs/user/` in English and Russian (a rough
  Russian text is fine, we will polish it).
- Commit messages are in English, in the imperative mood ("Fix…", "Add…").
- Platform ports (macOS, other desktops) are very welcome; say which system you tested on.
