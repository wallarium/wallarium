# What the probes and the manager say to each other

Two tests read each file, one on each side, so neither side can change alone:
`tools/tests/test_manager_unit.py` and `the_probes_and_the_protocol_agree` in
`crates/wlr-control/tests/protocol.rs`.

- `probe-desired.json`: the documents that the probes in `tools/` give to `manager apply`. The Python
  test builds them again and compares; the Rust test decodes them with the types of the manager.
- `probe-status.json`: a status of a real manager with two separate processes, one restarted after a
  crash, and an assignment for a monitor that is not there. The Rust test decodes it and encodes it
  back without a difference (`diagnostics` has no fixed form and keeps only what the probes read); the
  Python test reads it with the readers of the probes.
