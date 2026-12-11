# Changelog

## 0.10.0

- Holder-signed delegation, part 2 (ledger #4946): a redirect namespace may carry `recovery`,
  the pinned key, validated at load, and a stored `head`. A pinned namespace is refused at load
  if it answers 301 or 308. New Sink `urn:name:repoint` takes a log (`log`, or `from` an IRI the
  caller may read), runs `delegation::repoint` against the stored head and stores the result.
  It declares and enforces no capability; the signature is the gate. A log holds at most 256
  records and 128 KiB. Each caller takes 6 attempts a minute for a namespace, and a namespace
  takes 30 verified changes an hour. A delegated name keeps its path (`acme/a/b` answers
  `https://new.example/a/b`), and the answer carries the head's `seq` and digest.
  **Breaking:** `Namespace` gains public fields `recovery` and `head`, `Resolution` gains
  `head_seq` and `head_digest`, and `ClaimError` gains `BadDelegation`.
  A registry with neither field loads unchanged and is written back without them. **Downgrade
  warning:** an older binary drops `recovery` and `head` when it next writes the registry, which
  erases the pins and stored heads, and the namespace answers from `target` again.
- Moved to ikigai-core 0.5.7 (ledger #4675), which enables clean cache reuse by default.
  The library, standalone server, and integration tests use the same core version.
- Added `delegation` (ledger #4919): a log of records that a namespace holder signs with an
  Ed25519 recovery key they hold. Each record says which resolver answers for the namespace.
  `verify` checks a log against the pinned key, and `repoint` accepts only a log that continues
  the head already held. Neither needs a registry, kernel or network, so a holder can move their
  names with this service stopped. The design, and the parts not wired in yet, are in
  `docs/design/holder-delegation.md`. New dependency: `ed25519-dalek` 2.2, already in the lock.
