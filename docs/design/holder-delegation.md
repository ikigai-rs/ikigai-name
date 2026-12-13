# A delegation the holder re-points with their own recovery key

Proposed design, 2026-12-11 (ledger #4919). The first part is built:
[`src/delegation.rs`](../../src/delegation.rs) holds the record, its signature and the checks
a resolver makes. It is a pure function of a pinned key and a log, with no service, store or
network. The registry field that records the pin, an endpoint that accepts a log, and storing
the accepted head are not built yet. See "Not built" below.

## The problem, as it stands at `0dd2a11`

A namespace's answer is whatever its registry entry says, and the only way to change an entry is
`urn:name:admin`. That needs `urn:cap:name:admin:<prefix>`, a capability this deployment issues
and checks. If this service stops, or stops cooperating, a holder cannot tell any other resolver
where their names now live in a way that resolver could check. The README already lists
"succession" as not built.

The model is did:plc (spec v0.3.1). An account holds a rotation key. Every change to where the
account is hosted is an operation that the key signs, and each operation links to the previous
one by hash. Anyone with the log can check it, so moving hosts needs nothing from the old host.

## The record

One delegation is one JSON object:

```json
{
  "namespace": "resmud",
  "seq": 1,
  "prev": "sha256:9f2c…",
  "resolver": "https://names.holder.example/",
  "recovery": "ed25519:3b6a27bc…",
  "sig": "<128 hex digits>"
}
```

| Field | Meaning |
|---|---|
| `namespace` | the claimed prefix, written exactly as the registry claims it |
| `seq` | 0 for the first record, then each record exactly one more than the one before |
| `prev` | absent at `seq` 0. After that, the digest of the record before |
| `resolver` | the `https://` resolver that answers for the namespace from now on |
| `recovery` | the key that may sign the **next** record. Repeating the same key keeps it, and naming a new key rotates it |
| `sig` | Ed25519 over the signing input, by the key the previous record named, or by the pinned key at `seq` 0 |

The signing input is not JSON. It is a fixed list of lines, in a fixed order:

```
ikigai-name-delegation/1
namespace: resmud
seq: 1
prev: sha256:9f2c…
resolver: https://names.holder.example/
recovery: ed25519:3b6a27bc…
```

A record is refused if any field holds a control character, so these bytes can only be read
back one way. Two readers in different languages therefore sign and check the same bytes, with
no JSON canonicalization to agree on. The record's **digest** is SHA-256 over the signing input
followed by `sig: <signature>` and a newline. A `prev` therefore pins the exact signed record
before it.

A log is the records in order, from `seq` 0. The **head** is the last record. Its `resolver`
is the answer, and its `recovery` is the key for the next change.

## Where the recovery key's public half lives

- **The holder** generates the key pair and keeps the private half. This service never sees it,
  and nothing here can sign for the holder.
- **The pin**: the key's public half (`ed25519:<64 hex>`) is recorded on the namespace's claim
  in the registry when the holder opts in. The registry is public data, and other resolvers copy
  it through a mirror or the read-only snapshot in
  [ipfs-resolution.md](ipfs-resolution.md). A resolver that has copied the pin once no
  longer needs this service. The holder can also hand the pin to a resolver directly.
- **Later keys** live only in the log. Each record names the key for the next one, so a
  rotation needs no change to the pin.

The pin is trust on first use. A resolver that first learns the pin from a compromised registry
learns the wrong key. Pin early, and compare it with the holder's own copy.

## What a resolver checks

`delegation::verify(pin, namespace, log)` returns the head or a refusal. For each record, in
order:

1. Its `namespace` is the one being resolved.
2. Its `seq` is its position in the log, starting at 0.
3. Its `prev` is absent at 0, and after that is the digest of the record before it.
4. Its `resolver` is an `https://` URL with a host.
5. Its `recovery` parses as an Ed25519 public key.
6. Its `sig` verifies, under Ed25519's strict rules, against the pinned key at `seq` 0, and
   after that against the previous record's `recovery`.

One bad record refuses the whole log. The refusal names the record by its `seq` and says why.

`delegation::repoint(current, pin, namespace, log)` decides whether a log replaces the head a
resolver already holds:

- It must verify, as above.
- If its head is the head already held, nothing changes (`Repoint::Unchanged`).
- If it is longer and contains the held head at the same `seq` (the same digest), it is a
  re-point (`Repoint::Moved`).
- If it is shorter, the resolver keeps the head it holds (a rollback refused).
- If it holds a different record at the held head's `seq`, it is a fork. The resolver keeps
  the head it holds and refuses the log by name.

There is no time window and no ranking between keys. did:plc has both, to let a higher-priority
key undo a lower one's change within 72 hours. This design has one key at a time. A holder
whose current key leaks can rotate it before the thief does, but cannot undo a rotation the
thief made first. Adding a second, cold key that ranks higher is the obvious next step. It is
left out until the single-key form has been used.

The limit, stated plainly: the pinned seq-0 key can sign a different log from record 0 at any
time. Any resolver that holds no later head accepts it (`repoint(None, …)`), so rotating
protects only resolvers that already hold the newer head. A leaked pin can be recovered only by
changing the pin at the registry. The test `a_leaked_pin_rewrites_for_a_fresh_resolver` pins
this behavior.

## Cached answers on re-point

- A resolver stores the head it accepted, not the answer it derived. An answer from a
  delegated namespace carries the head's `seq` and digest, so a cache key or `ETag` changes when
  the head changes.
- In ikigai, storing a new head is a write to the resource the answer was read from, and that
  write cuts a dependency (the kernel cuts a write's own target). It is not a golden thread: that
  term is for a name someone declares and cuts explicitly. The next resolve reads the new head. No answer derived from the
  old head is served after the write.
- HTTP answers for a delegated namespace are redirects. They should be `307`, or `302` with a
  short `max-age`, and never `301` or `308`. A browser keeps a permanent redirect with no expiry,
  and no later log can reach it. This rules out a permanent redirect on a delegated namespace,
  and the loader should refuse one.
- Caches outside this process see the change when their `max-age` runs out. Once a holder
  re-points, the old resolver may keep answering until then. The answer's `seq` lets a client
  that cares tell which head it got.
- A resolver that holds an older head and is shown a newer log re-points. A resolver that is
  shown an older log keeps its head. So a stale mirror cannot move a namespace back.

## Re-pointing with this service stopped

The holder signs a new record with their key, appends it to the log, and publishes the log
anywhere: their own site, a git repository, or IPFS. Any resolver that holds the pin runs
`verify`, or `repoint` against the head it holds, and follows the new `resolver`. Nothing in
that path calls this deployment. The tests in `src/delegation.rs` do exactly this, with no
registry, kernel or network.

## Decisions

Accepted on 2026-12-11:

- **A. One pinned key.** The limit is stated above. A higher-ranked cold key with an undo window
  is deferred.
- **B. The re-point Sink is gated by the holder's signature alone**, with no capability. Because
  anyone can call it, it carries a bound on log length or size and a rate limit.
- **C. This pull request merges as part 1.** The wiring (the registry pin field, the stored-head
  strategy, the Sink, and log fetch) is filed as a follow-up item.

## Built in part 2 (ledger #4946)

- `recovery` on a registry claim: the pin, validated at load. Only a `redirect` namespace may
  hold one, and one that does is refused at load if its status, or a rule's, is 301 or 308.
- `head` on the claim: the newest verified head (`seq`, `digest`, `resolver`, `recovery`),
  stored in the registry entry itself. It is written through the same compare-and-swap Sink as
  every registry edit, so the write cuts the dependency every cached answer was read from. While
  a head is stored its resolver answers in place of `target` and every rule. Retiring a namespace
  clears both fields.
- A delegated name **keeps its path**. A name below the prefix answers the resolver plus the
  part of the name below the prefix, joined and percent-encoded the way a `target` rule joins
  a capture (`acme/deep/term` answers `https://new.example/deep/term`; the prefix itself answers
  the resolver as written). A resolver with a path of its own is extended, not replaced. A
  resolver with a query or fragment is answered as written, since nothing can be appended to it.
- The answer carries the head's `seq` and digest (`head:<seq>:<digest>` on the resolve line,
  `name:headSeq` and `name:headDigest` in the Turtle record), so a cache key or `ETag` changes
  with the head, even when a new record names the same resolver.
- `urn:name:repoint`: takes `namespace` and a `log`, or `from` an IRI the caller may read. It
  declares no capability. A refusal names the cause: a bad signature or link (denied), a fork or
  an older log (conflict), a log over 256 records or 128 KiB (invalid argument), or too many
  attempts (retry after). Where a host gates the registry store, it binds this endpoint a grant
  for that write (`Kernel::with_grants`) and the write goes under it.
- **The rate limit has two parts.** Each caller (the principal its capability carries; callers
  that carry none share one "anonymous" bucket) takes 6 attempts a minute for a namespace,
  refused attempts included, so junk logs lock out only the sender. Each namespace also takes at
  most 30 stored changes an hour, and only a log whose signature verified and that moved the
  head counts against that ceiling, so a stranger's refused writes cannot use it up. The
  standalone server mints no principal per peer, so there every caller is "anonymous" and shares
  the 6 a minute; a host that authenticates its callers gets the per-caller form.
- **Downgrade.** A binary from before this change drops `recovery` and `head` the next time it
  writes the registry, so the namespace answers from its `target` again and the pin is gone.
  Keep a copy of the registry before downgrading.

## Not built

- A second, higher-ranked recovery key and a time window for undoing a change.
- A private namespace cannot be re-pointed by log: it is answered as unclaimed.
- The standalone server binds the Sink but wires no grant, so a store it gates refuses the write.
