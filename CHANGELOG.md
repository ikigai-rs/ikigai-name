# Changelog

## 0.10.0

- Moved to ikigai-core 0.5.7 (ledger #4675), which enables clean cache reuse by default.
  The library, standalone server, and integration tests use the same core version.
- Added `delegation` (ledger #4919): a log of records that a namespace holder signs with an
  Ed25519 recovery key they hold. Each record says which resolver answers for the namespace.
  `verify` checks a log against the pinned key, and `repoint` accepts only a log that continues
  the head already held. Neither needs a registry, kernel or network, so a holder can move their
  names with this service stopped. The design, and the parts not wired in yet, are in
  `docs/design/holder-delegation.md`. New dependency: `ed25519-dalek` 2.2, already in the lock.
