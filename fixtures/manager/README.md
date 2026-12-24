# What the probes and the manager say to each other

Tests on both sides read each file, so neither side can change alone:
`tools/tests/test_manager_unit.py` and `the_probes_and_the_protocol_agree` in
`crates/wlr-control/tests/protocol.rs`.

- `probe-changes.json`: what the probes in `tools/` ask of `manager change`. The Python test builds it
  again and compares; the Rust test decodes it with the types of the manager, and
  `the_probes_ask_for_what_the_file_takes` in `crates/wlr-config/src/tests/machine.rs` reads its keys.
- `probe-status.json`: a status of a real manager with two separate processes, one restarted after a
  crash, and an assignment for a monitor that is not there. The Rust test decodes it and encodes it
  back without a difference (`diagnostics` has no fixed form and keeps only what the probes read); the
  Python test reads it with the readers of the probes.
