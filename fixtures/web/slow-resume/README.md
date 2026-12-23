# Pages that resume late

Authored for this repository, 2026-12-23; no Workshop or upstream assets/code.

Both pages change their background every 50 ms. After a native pause, `index.html`
holds its main thread for six seconds before it goes on, and `stuck.html` never lets
it go. The CEF lifecycle tests in `crates/wlr-web/src/cef_session.rs` use them: the
first page has to come back by itself, the second only in a new browser.
