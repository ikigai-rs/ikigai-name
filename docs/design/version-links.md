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

A **pinned name** identifies that name and one immutable version. Reserve a
separate resolver face rather than adding a suffix to arbitrary existing paths:

```text
urn:name:version:<base64url-name>:sha256:<64 lowercase hex digits>
```

`base64url-name` is the unpadded base64url encoding of the UTF-8 bytes of the
canonical full following name. The digest is SHA-256 of the exact published
version bytes. For example, the canonical name `files/readme` is encoded as
`ZmlsZXMvcmVhZG1l`; an illustrative pinned name uses that component followed by
`:sha256:` and the 64 hex digits of the published bytes' digest. Parsing must
reject noncanonical encodings, invalid UTF-8, noncanonical names, malformed
hashes and unsupported algorithms; it must not silently reinterpret them.
This reserved face must be registered before deployment and checked against
existing `urn:name:*` bindings and HTTP routing. The encoding avoids ambiguity
between path separators, IRI colons and digest delimiters. It is a proposed
wire format, subject to interoperability review before implementation.

The canonical following name and tenant scope are part of the binding, even
when two names have the same bytes. The tenant comes from the authenticated
request context, as with existing names; a portable citation must also identify
the resolver or tenant authority when the same name can exist in multiple
tenants. The digest alone neither proves the version belongs to that name nor
authorizes its publisher. A version store must retain an authenticated,
append-only name-to-digest publication record scoped to the tenant, with the
publisher authority and a defined key rotation and transfer policy. Readers
must validate that binding under their trust policy as well as the bytes.

## Publication and resolution

1. Freeze the exact source representation bytes and media type, compute their
   SHA-256, retain the bytes and publish the authenticated binding. The initial
   profile hashes bytes as stored, without Unicode, RDF or JSON canonicalization.
   Changing serialization produces a different version. Record the representation
   format and any dependencies needed to interpret it. Do not claim that one
   digest identifies every negotiated representation or a whole abstract RDF graph.
2. Make the version retrievable and verify a read before atomically moving the
   following name's current pointer. Keep the previous pointer on failure.
   Retain published versions and their bindings according to an explicit custody
   policy, with independent copies and recovery checks. A hash does not make
   bytes available.
3. A following-name resolution returns the selected pinned name, digest, media
   type and authority context alongside the usual resolution. A pinned-name
   resolution looks up the exact tenant, name and digest binding and retrieves
   only that version. It verifies the bytes before delivery; a mismatch is an
   integrity failure, never a redirect or fallback to current content. The
   resolution record and document face must agree on the pinned identity. A
   content CID may be a retrieval locator, but is not automatically this digest:
   a UnixFS root can hash a DAG rather than the delivered file bytes.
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

A cache may retain verified immutable bytes keyed by tenant, canonical name,
algorithm and digest, subject to authorization and deletion policy. The
following pointer needs revision-aware invalidation or a bounded freshness
policy; an old cached pointer must not be represented as certainly latest.
Private bindings and bytes must not leak through shared caches or public
content-addressed storage. Delegated resolvers need an authenticated binding and
verified bytes under the same contract; a redirect alone is not proof.

## Citation

Cite the pinned name, its resolver or tenant authority, and enough descriptive
metadata for a reader to recognize the work when reproducing a particular
version. Include the following name as a separate discovery link when useful.
Use the following name alone when the intent is to follow the owner's current
publication, and record the access time and resolved pinned name if the exact
answer matters. A valid digest proves only equality to the selected bytes, not
accuracy, authorship, permission or continuing availability.

## Work before implementation

- Agree the wire syntax, authority and tenant portability, version-store and
  signed-binding formats, key succession, retention and deletion policy.
- Exercise publication and pointer changes, two tenants and private claims,
  malformed names, a missing version, wrong bytes, unavailable storage,
  concurrent pointer updates, stale caches and retired names.
- Verify that a citation still resolves to the original bytes after the following
  name moves, and that historical lookup and negotiated representations never
  substitute different bytes. Test delegation and independent restoration.
- Specify migration and response formats for JSON, Turtle, plain text and HTTP,
  including cache behavior and accessible errors, before enabling the feature.
