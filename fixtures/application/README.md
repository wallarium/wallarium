# Application classification and refusal cases

First-party metadata authored for this project. No Steam assets, executable files,
scripts, symlinks, or usable application payloads are included. File references
are deliberately inert strings; never execute or fetch them in a test.

These cases prove classification/refusal only. They cannot prove Application
rendering, Wine compatibility, sandboxing, or Windows embedding.

`project.json.type` is authoritative and ASCII case-insensitive. Missing or
non-string types are invalid; extensions do not fill in the type. Known
application metadata must produce an application-specific `Unsupported` for
playback, before resolving `file`, preview, package, shared assets or GPU.

| Directory | Metadata classification | Playback expectation |
| --- | --- | --- |
| explicit | Application | application-specific Unsupported; referenced EXE absent |
| mixed-case | Application | application-specific Unsupported |
| uppercase | Application | application-specific Unsupported |
| html-reference | Application | application-specific Unsupported; do not start browser |
| scene-reference | Application | application-specific Unsupported; do not parse scene.json |
| missing-file | Application | application-specific Unsupported; no entrypoint required for refusal |
| null-file | Application | application-specific Unsupported |
| numeric-file | Application | application-specific Unsupported |
| traversal | Application | application-specific Unsupported; do not resolve parent path |
| absolute | Application | application-specific Unsupported; do not read host file |
| windows-drive | Application | application-specific Unsupported; do not reinterpret drive path |
| unc | Application | application-specific Unsupported; no network/file access |
| url | Application | application-specific Unsupported; no request |
| shortcut | Application | application-specific Unsupported; no shortcut expansion |
| command-text | Application | application-specific Unsupported; no shell invocation |
| poison-package | Application | application-specific Unsupported; malformed scene.pkg ignored |
| legacy-no-type | Invalid | missing required type; no inference from .exe |
| null-type | Invalid | type must be string |
| numeric-type | Invalid | type must be string |
| unknown-type | Unsupported type | no fallback scene parse or .exe inference |
| scene-exe | Scene | metadata classifier only; never infer Application from extension |
| web-exe | Web | metadata classifier only; never infer Application from extension |

`scene-reference/scene.json` is valid JSON with minimal scene-shaped data. The
application type must refuse before parsing it, even though its extension could
otherwise suggest a scene. `poison-package/scene.pkg` is deliberately invalid
text, not an archive. Tests should assert the application diagnostic takes
precedence over package errors.

These fixtures are intended for `wlr-content` and CLI tests. Dynamic tests
may additionally put a FIFO or escaping symlink at the referenced `file` path,
with a deadline: refusal must not block or access the target. No such special
files are checked into the repository. Cases with `file` absent/null/non-string
test the **refusal** policy; they are not claims about valid runnable projects.

The local official Sheep sample informed `legacy-no-type` (missing type + EXE
reference), but no original metadata values or payloads were copied.
