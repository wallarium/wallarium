# Manager configuration examples

First-party, inert examples; no wallpaper or executable payloads are included.
The absolute paths are deliberately fictional. Replace them with your own local
project and trusted resources before requesting an assignment.

`config-v1.json` is the current user-input schema. Each output occurs once; paths
are absolute UTF-8. Defaults are 30 FPS and silent audio. Web assignments additionally
need `web: {"helper":"/absolute/helper","runtime":"/absolute/runtime","timezone":"UTC"}`.
An absent output retains pending intent and does not become Applied. The internal
private `manager.json` envelope stores confirmed and desired assignments separately;
it is not this input file. Do not place PIDs or process commands in user config.

`config-v0.json` documents the supported minimal predecessor. It migrates to v1
with default settings on the next successful save. It is not an import format for
upstream Windows/Steam configuration. Unknown versions and unknown fields fail.

The foreground owner is explicit:

```text
wallarium manager serve --state-dir ABSOLUTE_PRIVATE_DIRECTORY
wallarium manager status --state-dir ABSOLUTE_PRIVATE_DIRECTORY
wallarium manager apply --state-dir ABSOLUTE_PRIVATE_DIRECTORY --config ABSOLUTE_CONFIG_FILE
wallarium manager stop --state-dir ABSOLUTE_PRIVATE_DIRECTORY --output OUTPUT
wallarium manager start --state-dir ABSOLUTE_PRIVATE_DIRECTORY --output OUTPUT
wallarium manager recover --state-dir ABSOLUTE_PRIVATE_DIRECTORY --output OUTPUT
```

The state directory's parent must already exist. No OS autostart is installed.
`apply` accepts an asynchronous intent: inspect status to distinguish waiting,
prepared, activating, active-submitted and failure. A lost acceptance reply is
reconciled through status, not assumed cancelled. `stop` cancels pending intent
before requesting retirement of exact manager-owned workers. Recovery selects
the last-confirmed assignment and refuses unconfirmed owned cleanup.

These examples and CPU checks do not prove native source activation, visual takeover,
audio retirement or full manager readiness.
