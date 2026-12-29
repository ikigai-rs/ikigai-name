# Changelog

## Unreleased

- A redirect namespace may name a **table** of names (ledger #5412): `"table":
  "urn:file:id.names.json"`, a document read through the kernel holding `{"rows": [...]}`,
  each row a `name` with a `target` and optional `status`, or `retired` with a reason (410).
  An exact row answers first, then the rules, then the target. With `"names": "exact"` the
  namespace needs no target, and a name with no row and no rule is 404, counted as a miss
  and not as a name resolved. A table is refused whole, naming the namespace and the row,
  for a repeated name, a name not in canonical form, a target or status a rule would
  refuse, an unknown key, a retired row with no reason, or more than
  `limits.max_table_bytes` (default 16 MiB). A refused table answers that refusal for its
  own namespace only; every other namespace is served as before. The resolution says
  `row` in JSON, `name:row` in Turtle and `row:<name>` in the line. The owner reads rows at
  `urn:name:namespace:prefix:{prefix}:name:{name}` and lists them at
  `urn:name:namespace:prefix:{prefix}:name`.
- **Upgrade.** An older registry loads and is written back unchanged on this version.
  A registry naming a table on an **older version**: a namespace with `"names": "exact"`
  and no target is refused there (the whole registry, naming it), which is loud. A
  namespace that keeps a target **silently answers that target for every name**, including
  the names its table retires, because older versions ignore `table` and `names`. Manual
  step before running an older version: remove `target` from every namespace whose table
  retires a name (so the older version refuses the registry instead of answering), or
  stay on this version.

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
