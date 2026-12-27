# zbus 5.19.0 with a security correction

This is `zbus` 5.19.0 from crates.io (archive SHA-256
5db4be7c075cb421e4b7ee645541604239bd243ba7c357511f4ff3a74b555907, upstream
commit 7518d73db4dbf830ec1c9c43865bf8aeae9a8ffd, MIT, see `LICENSE`).

It closes [RUSTSEC-2026-0724](https://rustsec.org/advisories/RUSTSEC-2026-0724):
one message with an unknown header field, or an unknown flag, ended the
connection to the bus. Upstream corrected that in 6.9.0 and 6.0.0. The pinned
agent-desktop asks for exactly 5.19.0, and there is no corrected 5.x release.

Changes:

- `src/message/field_code.rs`, `src/message/fields.rs`: a field with an unknown
  code is skipped, code 0 stays an error, as in
  [zbus 2251](https://github.com/z-galaxy/zbus/pull/2251).
- `src/message/header.rs`: unknown flags are ignored.
- `Cargo.toml`: without the examples, tests, benchmarks and their dependencies.

The test `crates/desktop/tests/dbus_unknown_header.rs` sends such messages.

`cargo audit` compares versions of published packages and does not see this copy.
Look at the advisories for `zbus` by hand for as long as it is here, and remove
it once agent-desktop accepts a corrected release.
