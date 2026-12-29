# Changelog

## Unreleased

- Registries with one entry per name load faster (ledger #5422). The resolver checks
  neighboring prefixes in segment order and reuses recent results when the registry
  bytes match. An edit still takes effect on the next read.

- The standalone server answers names of up to 16 path segments (ledger #5411). It had routes for
  one and two, so `GET /catalog/item/2019/42` was `404` although a rule matched it. A hosted
  namespace, a redirect with rules and a retired one all answer at any of these
  depths as they did at two.
  **Upgrade from older versions:** nothing to do. A path of three segments or more under a claimed
  prefix used to be `404` and now answers as its namespace says: `/resmud/core/a/b` answers the
  document `/resmud/core/a` does. A namespace that wants `404` for names it does not hold sets
  `"names": "exact"` or `"terms"`, as before.
- A console for the owner of a domain of names, in [`console/`](console/README.md): pages and an
  API over the registry file the resolver serves, with a history, a trial of each change, and
  undo. It is a separate, unpublished crate (`ikigai-name-console`), it opens only on this
  machine until it has sign-in, and nothing in this crate changes.

## 0.10.1

- Moved the `git` feature's outbound HTTPS client to reqwest 0.13 (ledger #4712),
  with rustls 0.23.48 as its floor. reqwest 0.13's `rustls` feature replaces 0.12's
  `rustls-tls` and builds on aws-lc-rs instead of ring; ring has no ML-KEM, so every handshake
  was classical X25519 before. From rustls 0.23.48 the client offers X25519MLKEM768 first
  (before that only with rustls's `prefer-post-quantum` feature, which reqwest does not turn
  on), so a request to a server that offers the hybrid post-quantum key exchange now
  negotiates it. `tests/tls_kx.rs` checks it against a local rustls server; it fails on
  reqwest 0.12 and on rustls 0.23.46. ring is no longer in the build.
  A patch release: reqwest and rustls appear in no public type, and the library alone does
  not link them.
  **Behavior change:** reqwest 0.13 verifies server certificates through the operating
  system's trust store (rustls-platform-verifier), where 0.12 used the bundled Mozilla roots.
  A host needs its CA certificates installed.
  **Build cost:** the release binary with `git` grows from 21.6 MB to 23.1 MB (about 7
  percent), and a cold release build is about 12 percent slower (26.7 s to 29.9 s on a
  14-core machine). aws-lc-sys builds with a C compiler alone; no cmake.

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
