# First-party URL path namespace controls

These tiny authored files exercise15blocking script references. Six directory/file
paths have spaces, two have Unicode, and literal percent filenames distinguish
one URL decode from repeated decoding. `a%2eb.js` and `a.b.js` contain different
bytes; loading the latter is an error. `%2e.js` is a literal encoded-looking name,
not an instruction to decode again. Entry `入口 % start.html` tests startup URL
encoding including Unicode, spaces and percent. `+` is never form-decoded.

HTML uses ordinary `./` relative references. CEF's URL resolver canonicalizes
these before HTTP requests; direct noncanonical request-path dot components are
still rejected at the filesystem boundary. No authored third-party assets are
copied. Successful load makes the whole page literal RGB(19,79,157); missing or
misresolved scripts leave red. CPU HTTP resolution is not CEF execution proof.
