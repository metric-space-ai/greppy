# zbus 5.19.3 under the version number 5.19.0

This is `zbus` 5.19.3 from crates.io (archive SHA-256
02fe17943936ef422f1e867126531aff27e0380c0d7e4485deb083601536085b, upstream
commit c77278cb441464768990ae70164eb564ba3fad59, MIT, see `LICENSE`). The source
is unchanged.

The pinned agent-desktop asks for exactly 5.19.0, which has three advisories that
5.19.3 corrects:

- [RUSTSEC-2026-0724](https://rustsec.org/advisories/RUSTSEC-2026-0724): one
  message with an unknown header field or flag ended the connection to the bus;
- [RUSTSEC-2026-0740](https://rustsec.org/advisories/RUSTSEC-2026-0740): one
  message could end the connection, cause a panic or use up memory;
- [RUSTSEC-2026-0752](https://rustsec.org/advisories/RUSTSEC-2026-0752): a service
  that registers objects while it answers calls could stop answering.

Changes, all in `Cargo.toml`: the version number, and no examples, tests,
benchmarks and their dependencies.

The test `crates/desktop/tests/dbus_unknown_header.rs` sends such messages.

`cargo audit` compares versions of published packages and does not see this copy.
Look at the advisories for `zbus` by hand for as long as it is here, and remove
it once agent-desktop accepts a corrected release.
