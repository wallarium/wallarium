# Page that answers late

Authored for this repository, 2026-12-23; no Workshop or upstream assets/code.

The page changes its background every 50 ms and holds its only thread for a while:
`loading.html` for four seconds right after it loads, every page for `work` seconds when
that property changes and for four seconds at the first loud sound, `stuck.html` for ever,
`stuck-later.html` two seconds after it is shown. `reloading.html` never gets to a picture in a view 192 wide. The tests in `crates/wlr-web/tests/cef_late_page.rs` use it.
