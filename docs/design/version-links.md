# Following and pinned names

Proposed design, 2026-12-11. This is a design note, not a description of an
implemented API or a claim of RecordWeb conformance. Start with an opt-in
version store and resolution record; do not change the meaning of existing names.

## Baseline

At commit `0dd2a118cc15a7c544dbee2647f1007c3d5873eb`,
[`tests/content_resolution.rs`](../../tests/content_resolution.rs) supplies a
current and a past registry for `files/readme`. The current entry has one CID,
while `a_past_answer_comes_from_the_past_registry` asserts a different CID for
the same name at a past date. The registry's content strategy stores one CID
per name, and `as-of` selects a historical registry by time, not by digest.
Without a history source that request is refused. Thus the existing interfaces
can follow a changing binding and can ask about a time, but do not give a
citation a stable name for a particular version of that binding.

The distinction is inspired by the [RecordWeb Protocol draft](https://recordweb.github.io/rwp/)
and [RecordWeb Concept draft](https://recordweb.github.io/rwc/), dated November
30, 2026. RecordWeb's version hash identifies a finalized version in a record;
its rules for hashing, identity, finalization and proofs are specific to that
protocol. The design below does not treat an arbitrary byte digest as an RWP
version hash or assert RWP compatibility.

## Names and identity

A **following name** is an existing canonical name, for example `files/readme`.
It continues to resolve using the current registry and its strategy. An owner
that opts into versions publishes a current version for that name. “Current”
means the owner's explicitly selected version at the resolver's observed
revision, not the newest timestamp or a guarantee that every replica is fresh.
Concurrent branches require an explicit selection; otherwise resolution reports
ambiguity rather than choosing arbitrarily. The response identifies the selected
pinned name and revision so a reader can retain what it saw. Existing names and
strategies without this opt-in keep their present behavior.

A **pinned name** identifies that name and one immutable version. For
`files/readme`, the reserved face is
`urn:name:version:digest:sha256:{hex}:name:files/readme`, with `{hex}`
replaced by the 64 lowercase hexadecimal digits of the version digest.
The binding includes the tenant, canonical name, algorithm and digest.
Two names with identical bytes still have distinct bindings. A digest
does not establish who published those bytes or under which name.

## Publication and resolution

1. Freeze the exact source representation bytes and media type, compute their
   SHA-256, retain the bytes and publish the authenticated binding as an
   append-only record. Changing serialization produces a different version.
   Freeze the media type and any dependencies needed to interpret the bytes
   in that record. Reject conflicting metadata for an already published pin. Do not claim that one
   digest identifies every negotiated representation or a whole abstract RDF graph.
2. Make the version retrievable and verify a read before atomically moving the
   following name's current pointer. The following answer depends on the
   owner's pointer Source, whose read hangs from the thread named after that
   pointer. Publishing a new current version writes the pointer through its
   Sink, which cuts the thread named after its target, as in
   [the Git refresh](../../src/git.rs). Dependent answers recompute on their
   next read. A failed publication or no-op keeps the pointer and does not
   cut its thread.
   Retain published versions and their bindings according to an explicit custody
   policy, with independent copies and recovery checks. A hash does not make
   bytes available.
3. A following-name resolution returns the selected pinned name, digest, media
   type and authority context alongside the usual resolution. A pinned-name
   resolution looks up the exact tenant, name and digest binding and retrieves
   only that version. It verifies the bytes before delivery; a mismatch is an
   integrity failure, never a redirect or fallback to current content. The
   resolution record and document face must agree on the pinned identity. A
   CID, if recorded, is a retrieval locator only.
4. An unknown binding is a miss; an authorized known binding whose bytes are
   unavailable is an availability failure; a mismatch is an integrity failure;
   an unsupported hash or representation is an explicit unsupported response.
   Unauthorized requests follow existing private-claim concealment. Retirement,
   deletion and legal access restrictions can prevent delivery; they never cause
   the pinned name to resolve to another version. Tombstones retain identity
   without promising access to deleted bytes. Specify exact HTTP and library
   errors in the implementation contract.

For a pinned request, deliver the frozen source representation. Conversion or
HTML rendering may be offered separately and labeled as derived, with the pinned
source identified; its bytes cannot be verified against the source digest. Do
not let negotiation silently substitute a different version. Existing `as-of`
continues to mean the registry and source at an instant, and may discover a
version if the historical binding was recorded. It is not a pinned name, and
a current pointer cannot prove a past answer. Define conflicts between `as-of`
and a pinned request as an explicit error in the implementation, rather than
quietly selecting either.

A successful pinned answer is cacheable and never changes to another
version. It does not depend on the following pointer's thread. The pinned
answer depends on the binding's retirement or withdrawal state. Retiring or
withdrawing the binding cuts that dependency so cached copies stop being
served. Cache verified bytes by tenant, canonical name, algorithm and digest.
The kernel keys cached answers on the capability fingerprint, so serving a
cached kernel answer needs no access recheck. An earlier unknown or unavailable
answer is not immutable. At the HTTP face, serve successful following and
pinned representations with `Cache-Control: no-cache` and a
representation-specific `ETag`, never `immutable`. Revalidate before reuse,
including authorization, and send a not-modified response only when the
authorized representation still matches. Add `private` for responses that
may be cached only by the requesting client. Private bindings and bytes
must not leak through shared caches or public content-addressed storage.
A redirect from a delegated resolver is not an authenticated binding.

## Decisions

Brian accepted all six decisions below on 2026-12-11.

### Name shape

Use `urn:name:version:digest:sha256:{hex}:name:{+name}`. The singular type
comes first, followed by named `digest` and `name` partitions. Use reserved
expansion for the final canonical name, as the
[HTTP resolution route](../../src/bin/server.rs) does for
`urn:name:resolution:iri:{+iri}`. Parse the fixed prefix and digest first,
then take the entire tail after `name:` as the name. Colons and slashes in
that tail are name data. Compared with a suffix on existing names, a
separate face leaves existing names alone. Compared with base64url, a
terminal tail preserves the readable name without needing another encoding
layer to protect subsequent delimiters. Reject noncanonical names,
malformed hashes and unsupported algorithms. Before implementation, test
round trips across the kernel and HTTP adapters, including percent escapes,
reserved URI characters and nested paths.

### Version custody

Use an opt-in version store for explicit publications rather than deriving
pins at read time from Git or the past registry. For a Git-backed namespace,
publish a pin from the accepted stored bytes, or explicitly import and
validate selected historical bytes before publishing them. Pinned resolution
uses the new store's binding and retained bytes, not the live Git history.
The existing [Git history lookup](../../src/git.rs) uses a branch and time
and can return committed bytes that were never accepted for serving.
The past registry tells which binding the resolver observed at a date, but
does not prove an explicit version publication or guarantee continued byte
custody. Either history can supply candidates for import. Neither replaces
an authenticated publication and a retention policy that survives history
rewrites or upstream loss.

A Git blob object ID hashes Git's object header (`blob {length}` followed
by a NUL byte) plus the blob bytes. It is not the raw-byte SHA-256 used
here, even in a Git repository that uses SHA-256. Record the Git object
ID as provenance if useful, and compute the version digest independently.

### Digest and representation

Use SHA-256 of the exact stored bytes. A Git object ID or a content CID is
not an interchangeable digest. Use a CID as a locator only, since a UnixFS
root can identify a DAG rather than the delivered file bytes. A canonical
representation could unify different serializations but would need agreed
rules per format and a separately specified digest profile. The initial
profile does no Unicode, RDF or JSON canonicalization, so a verifier can
hash the bytes it actually gets.

### Signing authority

Use the namespace holder or a signer the holder has explicitly authorized,
not the resolver operator merely because it serves the record. A bare
digest proves byte equality, and a resolver signature alone proves what the
resolver attested, not what the holder published. Sign the tenant-scoped
canonical name-to-digest binding under the holder's authority, and verify
it as well as the bytes. The signed binding and its key rotation should
share one record format and one authority model with the planned
holder-signed delegation records with recovery keys. Leave the format,
succession, rotation and recovery rules to that separate design.

### Citation authority

Keep the version name independent of deployment and pair it with an
explicit resolver or tenant authority in a portable citation. A bare
pinned name is ambiguous across tenants, while embedding one server's
address in the version identifier would bind the name to a deployment.
For HTTP, cite the authoritative HTTPS resolver origin, including the
tenant hostname where applicable, alongside the pinned name. Use that
origin to select the resolver, not as a substitute for validating the
binding. The request context determines the tenant, not a query argument.

### Current selection

Use the owner's explicit pointer, not a timestamp, branch tip or whatever
a replica saw arrive last. That preserves the owner's publication intent
when imports, concurrent writes or clock differences disagree. If there
is no unambiguous authoritative pointer, refuse the following answer
rather than guessing. A pinned name still selects its own binding.

## Deferrals

- Revisit the initial byte profile when a consumer needs one pinned name
  to verify across serializations. Specify and test a distinct canonical
  profile without reinterpreting existing byte-based pins.
- Add derived faces when a consumer needs, for example, a rendered HTML
  view alongside the pinned source. Specify how the view identifies its
  source and how its own bytes can be checked if needed. The source digest
  does not verify the derived bytes.

## Citation

Cite the pinned name, its resolver or tenant authority, and enough descriptive
metadata for a reader to recognize the work when reproducing a particular
version. Include the following name as a separate discovery link when useful.
Use the following name alone when the intent is to follow the owner's current
publication, and record the access time and resolved pinned name if the exact
answer matters. A valid digest proves only equality to the selected bytes, not
accuracy, authorship, permission or continuing availability.

## Work before implementation

- Agree on the wire syntax, authority and tenant portability, version-store and
  signed-binding formats, key succession, retention and deletion policy.
- Exercise publication and pointer changes, two tenants and private claims,
  malformed names, a missing version, wrong bytes, unavailable storage,
  concurrent pointer updates, stale caches and retired names.
- Verify that a citation still resolves to the original bytes after the following
  name moves, and that historical lookup and negotiated representations never
  substitute different bytes. Test delegation and independent restoration.
- Specify migration and response formats for JSON, Turtle, plain text and HTTP,
  including cache behavior and accessible errors, before enabling the feature.
