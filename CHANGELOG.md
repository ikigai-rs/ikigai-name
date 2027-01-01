# Changelog

## Unreleased (0.11.0)

- **Retired namespaces stay retired** (ledger #5440). Scripts that revive a retired prefix
  with an ordinary `urn:name:admin` update now fail without a write. To undo a retirement
  on the same running endpoint, send `prefix=<prefix> strategy=undo if-match=<content ID>`
  using the retired `urn:name:registry-source` version. Change the answer separately.
  A second `Delete` keeps the first reason and writes nothing; it used to replace the reason.
  The registry format is unchanged. Older retirements need the operator's history.

- **Console forms fit on narrow screens** (ledger #5566). At 320 CSS pixels, long domain
  names wrap and the redirect chooser fits the form. Shorter choices keep the status codes,
  with the details in the hint below.

- **Console restart waits briefly for its folder** (ledger #5600). Opening a store retries a
  busy lock for up to half a second, allowing a child between fork and exec to release an inherited
  descriptor. A second console still receives the same refusal when the lock stays held.

- **Move a domain to another server** (ledger #5477). The console's History page and
  `urn:name:domain:name:{host}:export` now return a repeatable tar archive with the domain's
  registry, tables, documents, state and change history. An unreadable table or document
  stops the export and is named in the refusal. The same read grant applies. Programs that
  parse the previous JSON response must request `application/json` with `Accept` or `as`.

- **The server's start line names the address it bound** (ledger #5524). The server binds its
  listener before it prints `ikigai-name-server: ADDR → …`, and ADDR is the address bound, so
  with `--listen 127.0.0.1:0` the line names the port the system picked; `certificate permission
  on ADDR/certificate` names the bound `--ask-listen` address the same way. The line now means
  the server listens. The server tests bind port 0 this way and read the line, so no test
  releases a port that another process can take first, and every test that waits for the server
  or another program has a 60-second deadline and fails with what it printed.
- **The console proves a domain is yours and reads its DNS records** (ledger #5419). A domain's
  setup gives a TXT record at `_ikigai-name.{host}` whose value is made for that domain and the
  person the door names (the operator at this machine, or a client over QUIC): 128 bits, made
  from a random key kept in `DIR/console/proof-key` (never in the resolver's folder), the same
  after a restart. Setup now reads the domain's CNAME, its addresses, whether it is the top of a
  zone (where a CNAME cannot be, so an address record is accepted) and the TXT records at the
  proof's name, and says which record is missing or wrong and what DNS holds. `setup` answers
  `proof` and `points`, each with `says` (`ok`, `missing`, `wrong` or `unknown`; `proof` also `too_long`), and `ok` needs
  the proof too. DNS is asked through `hickory-resolver` 0.26 with no TLS or DNSSEC features: the
  machine's own name servers, or the ones `--dns ADDR` names; never one a caller names. Each
  question has a 3-second deadline; a person may have DNS asked 30 times a minute and a domain 20,
  and past that setup answers `asked: false` and `retry_after` in seconds; answers are used again
  for 2 seconds, since a page is drawn from the resource more than once. An answer is data: at
  most 16 records of a kind shown, after every one is compared, with how many more there were;
  300 characters each; control, bidirectional and zero-width characters replaced; each value in
  quotation marks and escaped on the page. At a zone's top `records` gives one A or AAAA row for
  each of the resolver's addresses; when the top is not known (`points.zone_top` null: not asked,
  no answer, or a failed SOA question) it gives both choices, each saying `when`. A domain that is
  a CNAME for any name but the resolver has its addresses left out of setup and the address
  resource, as that name may be inside this machine's network; a chain of CNAMEs that reaches the
  resolver's addresses is right. The hosts file is never read. `proof-key` is written whole with
  mode 0600 and checked at the start: wrong length or readable by others stops the console with
  one sentence. With no DNS settings and no `--dns`, the console starts and setup says it cannot
  ask. A domain whose proof name passes 253 characters is told it is too long. A caller who may not read a domain gets the
  404 of a domain nobody added, and DNS is not asked. Nothing is kept about who asked: counts live in memory for a minute.
  **Changed:** `setup`'s `record` is now `records`, a list; a domain whose CNAME or
  addresses were right is no longer `ok` until its TXT record is there; `ikigai_name_console::data::Lookup` takes a name and what to ask and answers
  `dns::Records`; `system_lookup` takes the name servers and can fail.

- **Rust 1.89 is the minimum** (was 1.88), for `ikigai-name` and the console both: the
  console's QUIC door takes `ikigai-quic`, which brings in `ikigai-resolve`, and that declares
  1.89. The workspace is checked as one, so the crate's promise rises with it.
- **The console takes callers on other machines** (ledger #5415): `--quic ADDR --clients FILE`
  opens a QUIC door where each caller is known by its pinned client certificate and holds the
  domains its entry lists, to read or to change, one by one. A domain it does not hold answers
  404, as one nobody added; it never adds a domain or makes one live. The history names it
  `urn:name:console:client:{name}`, at the console's own time. The clients file is read at every
  connection, and a connection lives five minutes at most.
  A clients file that lists a name or a certificate twice, or a client named `operator`, is
  refused and names it. Asking the console's DNS where a host points is granted host by host
  (`urn:cap:name:console:address:{host}`): a caller's own domains and the resolver's host.
- The resolver and the console as two system users: unit files in `console/deploy/`, a README
  table of what each may write, and a threat model.
- Two tests prove one domain's caller can neither read nor change another's: one walks the HTTP
  routes from the code (and the screens from `screen::SCREENS`), the other every name the kernel
  binds, as the QUIC door answers any of them. Each compares the whole answer with a domain
  nobody added, the host replaced, and the other domain's registry and history bytes; another runs
  the console beside the real resolver and sees a change made over HTTP and over QUIC answered.

- **The console changes names that are rows of a table** (ledger #5414): a name below a
  redirect entry with a `urn:file:` table is read, changed, tried, retired and undone
  through the same addresses and history as a name that is an entry of its own. A changed table
  is prepared beside itself, recorded, compared and renamed before the registry; a crash between
  the record and the rename is finished, or undone when a file was edited meanwhile, at the next
  start. The history of a table's names starts at this upgrade; an older console leaves the table
  alone again and ignores `*.next.*` files beside it. The export does not carry a table's rows
  yet: it is the registry and the history.
- Whatever happens, a changed row has its record: a rename that fails part way, or a crash after
  the first rename and a hand edit before the restart, keeps the record of what changed, and
  says in `unsaved` what did not. The hand edit stands. A request lists its files in
  `console/{host}/saving.json` until they are renamed. The history keeps `unsaved` once, on the
  request's last change; the API fills it in on every change of the request, and the history
  and change pages say it in words.
- A `saving.json` that is cut short, empty, not JSON, another domain's, of another change, or a
  folder is set aside as `saving.json.damaged` at the start: the record of the last request is
  kept, each file that still holds what the request read is finished, a hand edit stands, and the
  console says that which files were renamed is not known. Later writes are not refused for it.
- A save that fails before any rename takes its record out of the history before it deletes its
  prepared files, so a kill between the two never leaves a record of a change that never
  happened. A save that fails part way does the same. Recovery deletes only the prepared files its
  request names, and leaves any other alone.
- A file edited by hand after a crash, when its own rename had already happened, keeps the record
  of what the request changed in it: the names in it were answering with the new target.
- `Exists` on a row of a table is answered as a read; only writes are refused.
- **Going back to an older console:** first let this one finish an interrupted save (start it
  once, and see that `console/{host}/saving.json` is gone). An older console does not read the
  list of files, so it would not finish a table renamed part way, and would not know which
  names of the request were saved.
- The console follows no link to a table, as the resolver does not, and shows such a table as
  left alone; prepared tables are found beside the registry's own name, link or not.
- A table is checked once for each content, as the registry is: with 20,000 rows, a question
  about a name outside the table went from 13.6 ms to 0.10 ms (release build on one macOS machine,
  `cost_of_a_name_beside_a_table_of_twenty_thousand_rows`).
- Moving names from entries to a table changes the answers below a name: an entry answers for
  everything under it and a row only for itself (`id/ann/cv` 303 becomes 404; below a retired
  name, 410 becomes 404).
- The table faces of the resolver (`urn:name:namespace:prefix:{prefix}:name[:{name}]`) refuse
  every verb but a read; before, a Sink or a Delete was answered as a read. The public resolver
  binds none of the console's writes, and a test says so.
- The console's trial answers `asked`: the names already counted in the domain's `seen/`
  (`--count-names`) that the change would answer differently, a row for itself and an entry
  for every name below it too, the first 100 of them with `asked_count` for all, and a warning
  in words. A name people asked for that answered 404 is not counted yet (ledger #5464). It
  reads the sets as they are and records nothing.
- **Domains as data** (ledger #5413): `--domains FILE` names a domain set under `--root`
  (`urn:name:domain`, `urn:name:domain:name:{host}`; states `waiting`, `live`,
  `suspended`, `left`, each with `since`). The server reads it every 2 seconds, uncached
  even with `--cache-files`, and serves a `live` domain from `--root/HOST` without a
  restart; a suspended one stops within the same 2 seconds. A live domain whose directory
  is missing or shared, or whose registry is refused, is logged and not served, and the
  other domains keep answering. `--ask-listen ADDR` answers a TLS proxy's certificate
  question (`GET /certificate?domain=HOST`, Caddy's `on_demand_tls` `ask`) on a loopback
  listener of its own: 200 for a live, served domain only. A server started with
  `--tenant` flags only behaves as before. New library module `ikigai_name::domain`.
  A domain already served wins a shared directory whatever the names sort as (after a
  restart, the earliest `since`); a directory outside `--root` is refused. `--domains`
  combines with `--count-names` and `--flush-every`. `urn:name:domain:name:{host}`
  declares `host` as a binding. The `--domains` path is read by its canonical name.
- Whether a path is a redirect (so `Accept` cannot make it a 406) is decided from the
  request's own host's registry, for `--tenant` hosts too: one host's registry no longer
  changes another's answers. This uses `EdgeConfig::around_fn`, so the server now needs
  ikigai-web 0.8.2 (from 0.7.0); with it the server keeps a connection open for a client
  that asks `Connection: keep-alive`.
- **Breaking** (library): `Strategy::Redirect` gains `table` and `names`; `Redirection`
  gains `row`; `Limits` gains `max_table_bytes`; `Resolution` gains `row`; `ClaimError`
  gains `BadTable`. Code that builds or matches these exhaustively must name the new
  fields and the new variant, so the next release is 0.11.0.
- A redirect namespace may name a **table** of names (ledger #5412): `"table":
  "urn:file:id.names.json"`, a document read through the kernel holding `{"rows": [...]}`,
  each row a `name` with a `target` and optional `status`, or `retired` with a reason (410).
  An exact row answers first, then the rules, then the target; a stored delegation head
  answers before all of them. With `"names": "exact"` the namespace needs no target, and a
  name with no row and no rule is 404, counted in `seen/` as a miss and not as a name
  resolved, as a retired row is. A table is refused whole, naming the namespace and the
  row, for a repeated name, a name not in canonical form or holding a space or a control
  character, a target or status a rule would refuse, 301 or 308 where the namespace pins a
  recovery key, an unknown or repeated key, a retired row with no reason, more than
  `limits.max_table_bytes` (default 16 MiB), or a table that cannot be read (a missing
  file is a 500, never a 404). A refused table answers 500 for its own namespace only,
  saying to the public only that the namespace's table is refused; the row is named in the
  server's log, in `--check` and to the owner. Every other namespace is served as before.
  The resolution says `row` in JSON, `name:row` in Turtle and `row:<name>` in the line. The
  owner reads rows at `urn:name:namespace:prefix:{prefix}:name:{name}` and lists them at
  `urn:name:namespace:prefix:{prefix}:name`. `--check` reads and parses every table.
  A lookup is one hash probe; the parsed table is kept per tenant, namespace and table,
  and over a cacheable source (`--cache-files`) a lookup reads
  `urn:name:table-id:prefix:{prefix}` instead of reading and hashing the table. Without
  it, each lookup hashes the table: see the README for the cost. A table read as of a
  date is kept apart from the current one, so a question about the past never makes the
  next current lookup parse again, and is held to today's `max_table_bytes` in every
  face. A refused table is written to the log once when it is first found (an unreadable
  one again only after a read in between); one read as of a date is not logged.
- `urn:name:admin` and `urn:name:claim` accept `table` and `names` (`any` or `exact`)
  for a redirect, and `target` is optional with `names=exact`. An update to a namespace
  that names a table, or `names: exact`, and leaves it out is refused and writes nothing,
  whatever strategy it names (a change to `hosted`, `mirror` or `content` too); an empty
  `table=` or `names=any` drops it.
- **Upgrade: an older registry on this version.** It loads and is written back unchanged,
  except for these shapes on a `redirect`, where older versions ignored `names` and
  `table` (fixtures in `tests/fixtures/older-redirect/`):
  - `"names": null` or `"table": null`: as if left out. No change.
  - `"names": "exact"` written by hand: **changes the answer.** A name with no row and no
    rule is now 404 where it redirected to the target. Manual step: remove `names`, or
    list the names in a table.
  - `"names"` with any other word (`"some"`, `"terms"`), or `"table"` that is not an IRI
    (or not a string): **refuses the whole registry**, naming the namespace. Manual step:
    remove the key, or correct it.
  - `"target": ""` with no `"names": "exact"`: **refuses the whole registry**, naming the
    namespace, where before only that namespace failed when asked. Manual step: give it a
    target, or add `"names": "exact"` and a table.
- **Upgrade: a registry with a table on an older version.** A namespace with `"names":
  "exact"` and no target is refused there (the whole registry, naming it), which is loud.
  A namespace that keeps a target **silently answers that target for every name**,
  including the names its table retires, because older versions ignore `table` and
  `names`. Manual step before running an older version: remove `target` from every
  namespace whose table retires a name (so the older version refuses the registry instead
  of answering), or stay on this version. And an older binary **drops `table` and `names`
  for good** the next time it writes the registry (a claim, an admin update or a
  re-point): put them back by hand after returning to this version.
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
- The console takes names of up to 16 parts, as the server now serves them; it stopped at two.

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
