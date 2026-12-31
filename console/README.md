# ikigai-name-console

Pages and an API for the owner of a domain of persistent names.

```sh
cargo run -p ikigai-name-console -- ~/srv/console --as ann
# ikigai-name-console: http://127.0.0.1:1072/ (this machine only; there is no sign-in yet)
```

⚠ **There is no sign-in yet.** Whoever reaches the door is taken for the operator, so it refuses
to listen on any address but this machine's own.

A caller on another machine comes in by another door: QUIC, with a client certificate the
operator listed, and only to the domains listed beside it. See
[Callers on other machines](#callers-on-other-machines).

## What it does

- **Domains.** Add one, see the DNS records it needs (one that proves it is yours, one that points
  it here), and see whether they are there and, when not, what DNS holds instead.
- **Names.** Add a name, point it somewhere else, retire it with a reason. A retired name answers
  410 and is never given out again.
- **A trial first.** Every change opens a page that says what happens now and what would happen
  after, before anything is written.
- **History and undo.** Every change is kept: who, when, before and after. An undo is a new
  change. Undoing the change that added a name retires it, because someone may have used it.
- **Open pages stay current.** A change made by a program, by another person or by hand in the
  file shows on every open page.

## The API

The API is the same resources the pages show. Except for export, a browser gets a page and a program gets JSON.
`?description` on any address answers its OpenAPI description.

| address | methods | what it is |
|---|---|---|
| `/domain` | GET, POST | your domains, by name; POST adds one |
| `/domain/name/{host}` | GET, PUT | one domain; PUT its `state` (the operator's) |
| `/domain/name/{host}/name` | GET | its names, in order; `?q=` filters |
| `/domain/name/{host}/namespace/prefix/{prefix}/name/{name}` | GET, PUT, DELETE | one name; DELETE takes its reason as `?reason=` |
| `/domain/name/{host}/change` | GET, POST | the history, newest first, `?name=` for one name; POST makes one change, or a list that is made whole or not at all |
| `/domain/name/{host}/change/id/{id}` | GET | one change |
| `/domain/name/{host}/trial` | GET | what a change would do; writes nothing. `asked` lists the names people already asked for (the resolver's `seen/` sets, kept with `--count-names`) that would answer differently: the first 100, and all of them counted in `asked_count`. A name people asked for that answered 404 is not among them yet (ledger #5464) |
| `/domain/name/{host}/resolution` | GET | what the resolver answers for a name once the domain is live |
| `/domain/name/{host}/setup` | GET | what is done and what is missing |
| `/domain/name/{host}/export` | GET | [a tar archive of the domain](#moving-a-domain), or the original JSON on request |

```sh
N=http://127.0.0.1:1072/domain/name/id.example.org
curl "$N/trial?name=id/ann&target=https://example.org/ann"
curl -X PUT -H 'content-type: application/json' \
  -d '{"target": "https://example.org/ann"}' "$N/namespace/prefix/id/name/ann"
curl -X POST -H 'content-type: application/json' -d '{"undo": 1}' "$N/change"
```

- **Repeating a write is harmless.** It answers 200 and records nothing, with the same `version`
  or without one.
- **Two people at once.** Send the `version` you read, or `new` for a name that is not there yet.
  If the name changed since, the answer is 409 and nothing is written. `If-Match` and
  `If-None-Match` are refused: the web library checks them before the write and not with it, so
  two writers could both pass.
- **Lists come a page at a time.** 100 unless you send `limit` (1000 at most). `next` is the
  address of the rest, and null at the end.
- **Refusals name the field** and say what to send. A body with a field nobody reads is refused.
- **A name has two parts or more**, such as `id/ann` or `report/2026/spring`, and at most 16, which
  is what the resolver's server answers. A name answers for everything below it, so `id/ann` and
  `id/ann/cv` cannot both be names.
- **A domain that is not yours** answers exactly what a domain nobody added answers: 404.

## Where it keeps things

```text
DIR/domain/{host}/registry.json     what the resolver serves
DIR/console/{host}/domain.json      the domain's state
DIR/console/{host}/change.jsonl     its history, one change a line
DIR/console/proof-key               the key every domain's proof is made from (mode 0600)
```

Point the resolver at a domain with `--root DIR/domain --tenant {host}`. The registry is the
resolver's own format, so a domain set up by hand appears in the console, and entries the console
does not manage (a hosted vocabulary, rewrite rules) are shown and left alone. A table of names
is managed: see below.

A resolver started with `--cache-files` reads a changed registry only after a restart.

A write puts the new registry beside the old one, records the change, then renames. The changes of
one request are recorded together or not at all. After a crash or a full disk the folder holds the
old registry, or the new one with its record. One console holds a folder at a time.

**You may edit a registry by hand while the console runs.** Open pages show the edit. The name gets
a new version, so nobody writes over it without having seen it, and the next change to that name
keeps what you wrote as its "before". The history does not say who edited the file, or when.

### Moving a domain

On **History**, choose **Download the domain and its history (tar archive)**. The resource
`urn:name:domain:name:{host}:export` needs the same `urn:cap:name:domain:read:{host}` grant as
before. Keep the archive private. It includes private namespaces and who made each change.
It leaves out counts, visitors, the console proof key and other domains.

For example, with the console on its default port, use an empty destination and the same host.

```sh
curl --fail --output names.tar http://127.0.0.1:1072/domain/name/id.example.org/export
mkdir restored
tar -xf names.tar -C restored
ikigai-name-server --root restored/domain --tenant id.example.org
```

The resolver reads `restored/domain/id.example.org/registry.json` and its tables and documents.
Run `ikigai-name-console restored` to use the domain record and complete change history under
`restored/console/id.example.org/`. The same changes give the same versions and can be undone.
For repository-backed documents use the same `--git` settings. The archive holds the saved
document, its status when present, and the shapes. Configure credentials separately. The
console history covers console changes. A separate Git repository for `--history git` and
external services such as upstream resolvers remain separate dependencies.

Only regular files at relative paths are included. The archive is byte-for-byte repeatable
when the domain is unchanged. The console waits for its own writes. Avoid hand edits and
repository refreshes during export. If a table or document cannot be read locally, is linked,
or exceeds its limit, the export names it and sends no archive. Correct the file or registry
entry and try again.

**Upgrading a JSON client.** A caller that leaves the type open now gets `application/x-tar`.
Before parsing the response as JSON, request `Accept: application/json` over HTTP or pass
`as=application/json` to the resource. This keeps the original `domain`, `registry` and `change`
fields. That response contains references to tables and documents without their file contents.

### Proving a domain is yours

A domain's setup (`/domain/name/{host}/setup`) asks for two records, and says for each whether
DNS holds it, and what it holds when it is missing or wrong:

| record | name | value |
|---|---|---|
| TXT | `_ikigai-name.{host}.` | `ikigai-name-proof=` and 32 hex digits, made for this domain and you |
| CNAME | `{host}.` | the resolver's host (`--resolver`), below the top of a zone |
| A or AAAA | `{host}.` | at the top of a zone, one record for each of the resolver's addresses |

Many DNS services add the domain they manage to each name by themselves. Leave that part out
there: for `id.example.org` in a service that manages `example.org`, type `_ikigai-name.id` for the
TXT record and `id` for the CNAME.

The TXT value is a keyed hash (HMAC-SHA-256, cut to 128 bits) of the domain and the person the
door names: the operator at this machine (`--as`), or a client over QUIC by its name. The key is
32 random bytes made the first time in `DIR/console/proof-key`, so a value is the same after a
restart, and differs for each domain and each person. Other TXT records beside it, and a value
split into several strings, are fine. The value must be the whole record, exactly: one that only
contains it is wrong, and a TXT record reached through a CNAME at `_ikigai-name.{host}` is not
accepted (setup says a CNAME was found there).

**Keep `proof-key`.** Every value is made from it: if it is lost or replaced, every value changes,
and each person must add their TXT record again. It is written whole (to a new file, then
renamed) with mode 0600, and read when the console starts: a key of the wrong length, or one
others may read, stops the console with one sentence naming the file and what to do. A caller is
never told the file's path.

The top of a zone (a name that holds an SOA record, such as `example.org`) cannot hold a CNAME.
There setup asks for an A or AAAA record for each of the resolver's addresses, and accepts them.
When it is not known whether a name is a zone's top (DNS was not asked because of the limits, did
not answer, or failed the SOA question alone), setup shows both choices and says which applies
when. A CNAME is right when it names the resolver, and so is any chain of CNAMEs whose addresses
are all the resolver's.

When a domain is a CNAME for any name but the resolver, setup and the address resource give the
CNAME and leave its addresses out: that name may be one inside this machine's network. A CNAME
seen in the answer to any of the questions counts, since a domain's own name server may answer one
question differently from another. The addresses are still compared, to say whether the domain
points here.

DNS is asked through the machine's own name servers, or the ones `--dns ADDR` names (repeat it
for more; `IP` or `IP:PORT`). A caller never names one. The hosts file is never read: it is not
DNS. When the system has no DNS settings and no `--dns` is given, the console still starts and
setup says DNS cannot be asked, and why. One check asks nine questions (CNAME, SOA, A and AAAA for
the domain and for the resolver, and TXT for the proof), and the name server follows a chain of
CNAMEs with more. Each question has 3 seconds; a person may
have DNS asked 30 times a minute and a domain 20 times, after which setup still shows the records
to add and says, in `retry_after` and on the page, how many seconds to wait. Answers are used again
for 2 seconds. An answer is data: every record is compared, then 16 of a kind at most are shown
(with how many more there were), 300 characters each; control, bidirectional and zero-width
characters are shown as `?`, each value is shown in quotation marks, and the page escapes it; it
reaches no shell and no file name. A domain so long that `_ikigai-name.{host}` passes DNS's 253
characters is told its name is too long, and nobody is asked.

Going live by itself when the records are there, asking a domain's own name servers rather than a
recursive resolver, and checking again later are not done yet: setup checks when it is asked.

### A name may be a row of a table

An entry such as `{"prefix": "id", "strategy": "redirect", "names": "exact", "table":
"urn:file:id.names.json"}` gives each name below `id` the answer of its row in
`DIR/domain/{host}/id.names.json` (the resolver's table of names). The console reads, changes,
tries and undoes those names exactly as it does names that are entries of their own, through
the same addresses and in the same history: a caller does not see which a name is. The archive carries
the table once even when several entries share it. A changed row is written to the table and the registry is left as it is. A table that is not a
`urn:file:` file of the domain's folder, that is missing, or that the resolver would refuse is
left alone, as before.

A table is written as the registry is: prepared beside itself (`id.names.json.next.{id}.{digest}`),
listed with the names whose change it holds (`DIR/console/{host}/saving.json`), recorded with the
rest of its request, compared with what was read, and renamed, tables first and the registry last.
Whatever happens, a row that changed has its record. A crash between the record and the rename is
finished at the next start where each prepared file still replaces what the request read. When a
file was edited by hand meanwhile, the edit stands and its prepared file is deleted; what had been
renamed, or is finished now, keeps its record, and that record says in `unsaved` which names of
the request were not saved. If nothing was renamed, the request is removed from the history. A
rename that fails part way while the console runs is settled the same way, and the request is
answered with an error that names what did not change. An edit of a table by hand gets the row a
new version, as an edit of the registry does. The history keeps `unsaved` once, on the request's
last change; the API gives it on every change of the request, and the history and change pages
say which names were not changed.

A save that fails, before any rename or part way, corrects the history first and deletes its
prepared files second. So a prepared file that is gone means its file was renamed: a file edited
by hand after that keeps the record of what the request changed in it. Recovery deletes only the
prepared files its request names. A
`saving.json` that is cut short, empty, not JSON, another domain's, of another change or a folder
says nothing true: at the start it is set aside as `saving.json.damaged`, the last request's
record is kept as it is, each file that still holds what the request read is finished, an edit by
hand stands, and the console says on its standard error that which files were renamed is not
known. Before going back to an older console, start this one once so that an interrupted save is
finished and `saving.json` is gone: an older console does not read it.

Each file is compared again just before its own rename, so an edit by hand made while a save is
renaming its other files stands, and is settled as a rename that failed. A window of microseconds
stays, between that last read and the rename: an edit made inside it is overwritten. Only a lock
that every editor takes would close it, and an editor by hand takes none.

The console follows no link, as the resolver does not: a table that is a link, or that is reached
through a linked folder, is left alone and shown so. A table is found, prepared and recovered
beside the registry's own name, `DIR/domain/{host}/registry.json`, even when that is a link.

A table is changed only when the resolver reads it under the spelling its entry gives, and is left
alone and shown so otherwise: a path with a `.` or empty part (`urn:file:./id.json`,
`urn:file:a/./t.json`), a name not percent-encoded as the resolver spells it
(`urn:file:café.json` for `urn:file:caf%C3%A9.json`), or, on a volume that folds case, a name
spelled otherwise than on disk (`urn:file:N.json` for `n.json`).

**Moving names from entries to a table.** Stop the console, replace the entries `id/ann`,
`id/bob`, … with one entry `id` naming a table, and write the table with one row per name, each
saying what its entry said: the same `target` and the same `status` (a row with no status answers
with the entry's, and 302 when the entry names none), or `retired` with the same reason. Start
the console again. Every name keeps its answer, its version and its history, because a version is
the last change whose answer the name still gives, and an undo of a change made before the move
writes the row. Moving back is the same edit the other way. What changes is the answer *below*
a name: an entry answers for everything under it and a row only for itself, so `id/ann/cv`, a
303 while `id/ann` was an entry, is a 404 once it is a row, and below a retired name a 410
becomes a 404. Add a row for each such address people use before the move.

## Callers on other machines

```sh
ikigai-name-console ~/srv/console --quic '[::]:1073' --clients ~/srv/clients.json
# ikigai-name-console: quic://[::]:1073 (callers listed in --clients; this door's certificate is 3f…)
```

The caller speaks the ikigai wire protocol over QUIC (`ikigai-quic`), with TLS 1.3 and a client
certificate on both ends, to the same resources as the HTTP door: `urn:name:domain:name:{host}:change`
and the rest, with the same answers. There is no authority that issues certificates: each side
pins the other's. The door's own certificate and key are made the first time in
`--quic-identity DIR` (`DIR/quic` of the folder of domains unless given), the key readable by its
owner only; a caller pins `cert.pem`. The operator lists each caller:

```json
{"clients": [
  {"name": "ann", "certificate": "ann.pem", "read": ["id.example.org"], "write": ["id.example.org"]},
  {"name": "audit", "certificate": "audit.pem", "read": ["id.example.org", "names.example.net"]}
]}
```

- `certificate` is the caller's PEM, relative to the clients file. It is matched by the SHA-256
  of its DER. A name or a certificate listed twice is refused, naming it, so the history never
  blames one caller for another's change; so is the name `operator`, which the history page
  would show as the operator at this machine.
- `read` and `write` are domains, one by one. Changing a domain needs reading it, so `write`
  gives both. There is no "all domains", and a caller over QUIC never adds a domain or says that
  the resolver serves one: those stay with the operator at this machine.
- A domain a caller may not read answers exactly what a domain nobody added answers: 404.
- The history says `urn:name:console:client:{name}` made the change, at this program's own time:
  a `received` the caller sends is not believed.
- The file is read at every handshake and every new connection, and a connection lives five
  minutes at most, so a caller removed, or a domain taken from it, holds nothing longer than that.
  A file that cannot be read lets nobody in, and the console refuses to start on one. So does
  one fault anywhere in it: a single certificate file missing or unreadable, a name or a
  certificate listed twice, shuts out every caller, not only the one it names, until it is
  mended. The console says why on its standard error at each refused connection.

**The seam for other ways in.** `remote::grants` (in [`src/remote.rs`](src/remote.rs)) turns
who is asking into what they may do, and `door::operator` does the same for this machine. Signed
HTTP requests and sign-in with a passkey are items of their own; each is another way of knowing
who is asking that ends in a `remote::Client` and the same grants.

## Two programs, two users

The resolver and the console run as two system users, sharing one group, so the resolver cannot
change a name even if it is taken over, and every name keeps answering if the console stops.
Unit files: [`deploy/ikigai-name-server.service`](deploy/ikigai-name-server.service) and
[`deploy/ikigai-name-console.service`](deploy/ikigai-name-console.service).

```sh
groupadd --system ikigai-names
useradd --system --gid ikigai-names --no-create-home ikigai-name           # the resolver
useradd --system --gid ikigai-names --no-create-home ikigai-name-console   # the console
# One folder at a time: `install -d` gives the owner to the last folder only, and a folder
# above it left to root would keep the console from adding its domain (a 500).
install -d -o ikigai-name-console -g ikigai-names -m 0750 /srv/names
install -d -o ikigai-name-console -g ikigai-names -m 0750 /srv/names/domain
install -d -o ikigai-name-console -g ikigai-names -m 0750 /srv/names/domain/id.example.org
# The console's own: the history, the lock, a request being saved. The resolver has no need of it.
install -d -o ikigai-name-console -g ikigai-names -m 0700 /srv/names/console
# Before the resolver counts names for a domain: its seen/ folder, the resolver's own.
install -d -o ikigai-name -g ikigai-names -m 0750 /srv/names/domain/id.example.org/seen
# Who may connect over QUIC: nobody yet. The console does not start without this file.
install -d -m 0755 /etc/ikigai-name-console
echo '{"clients": []}' > /etc/ikigai-name-console/clients.json
chmod 0644 /etc/ikigai-name-console/clients.json
```

Copy the two programs to `/usr/local/bin` and the two unit files to `/etc/systemd/system`. Then
start the console, add the domain, and only then start the resolver, which exits when the folder
of a domain it serves is missing:

```sh
systemctl daemon-reload
systemctl start ikigai-name-console
curl --retry 5 --retry-connrefused -X PUT -H 'content-type: application/json' -d '{"state": "live"}' \
  http://127.0.0.1:1072/domain/name/id.example.org
systemctl start ikigai-name-server
```

| who | may write | reads |
|---|---|---|
| the resolver, `ikigai-name` | `/srv/names/domain/{host}/seen/` and nothing else (`--count-names`) | each domain's `registry.json` and tables, through the group |
| the console, `ikigai-name-console` | `/srv/names/domain/{host}/` (the registry, its tables and the files prepared beside them), `/srv/names/console/` (mode 0700: the history is the console's alone), `/var/lib/ikigai-name-console/` (its QUIC identity) | the resolver's `seen/` sets, through the group, for a trial's `asked` |
| nobody else | nothing here | nothing: files are made with `UMask=0027` |

Both units set `ProtectSystem=strict` with one `ReadWritePaths` each; the file modes above narrow
the resolver's further, to `seen/`. The clients file, `/etc/ikigai-name-console/clients.json`, is
root's, readable by the console's user, and written by neither program. It holds names, domains
and public certificates, never a key.

## Threat model

What the console protects: who may change where a domain's names point, and the record of every
change. What it does not have to protect: the names' answers, which are public and served by the
resolver.

| threat | what stops it | what remains |
|---|---|---|
| A page on another site makes the browser at this machine change a name | the HTTP door answers only its own `Host` on loopback, a write must come from its own origin, and `If-Match` is refused | a program on this machine is the operator: it holds every domain |
| Someone on the network reaches the HTTP door | it refuses to listen on any address but loopback | — |
| A caller over QUIC reads or changes another's domain | grants are per domain, from the clients file; another domain answers exactly what one nobody added answers. Two tests prove it with a caller's own grants: one takes the HTTP door's routes and screens from the code and sends every method, the other takes every name the kernel binds (`kernel.entries()`, which the QUIC door answers) and asks it with every verb, with arguments and without. Each answer, status and words, is compared with a domain nobody added once the host is replaced, and the other domain's registry and `change.jsonl` are the same bytes afterwards | — |
| Someone adds a domain they do not control, or claims one another person proved | the TXT record at `_ikigai-name.{host}` holds a value made for that domain and that person from a key only the console reads; a value for one person proves nothing for another, and nobody can make one without the key | setup says whether it is there; going live is still the operator's decision |
| A caller makes the console a DNS amplifier, or floods a name server through it | 30 checks a minute per person, 20 per domain, answers used again for 2 seconds, a 3-second deadline for each question, and only a domain the caller reads is asked about | a check is nine questions, more with a chain of CNAMEs; a caller with many domains asks for each. A domain shared by several callers shares its 20 checks: one reader can use them up for the others for a minute |
| A DNS answer carries markup, a huge record or control characters | an answer is data: bounded to 16 records of 300 characters, control characters replaced, escaped on the page, never a file name or a command | — |
| A caller points the console at a name server of its choosing | the name servers are the machine's or `--dns`; no argument names one | the operator's resolver is trusted for what it answers |
| A caller uses the console's DNS to look up another host (one inside this network, say) | asking where a host points is granted host by host: a caller's own domains and the resolver's host, and nothing for a caller with no domains; any other host is refused. A caller's own domain may be a CNAME for a name inside this network: then setup and the address resource give the CNAME and no address, and the addresses only decide whether the domain points here. The hosts file is never read | the caller learns whether its CNAME's addresses are the resolver's, and what its own domains' CNAMEs name |
| A stolen client certificate and key | the operator removes the caller from the clients file: refused at its next connection, and cut off within five minutes | what it changed before; the history names it, and each change can be undone |
| A caller backdates a change in the history | the time is this program's own on the QUIC door | — |
| The resolver is taken over | it runs as its own user, and may write only its counts | it may answer wrongly while it runs; the registry is untouched |
| The console is taken over | it runs as its own user, with no write outside its folders | it can change every name it serves: it is the authority |
| The console stops or its door is flooded | the resolver reads the files on its own, so every name keeps answering | no change can be made until it is back |
| Two writers at once | `version` is checked with the write; 409 and nothing written | — |
| A crash mid-write | prepared files, a record, then renames, finished or undone at the next start | see "Where it keeps things" |
| A hand edit of a file | shown on every open page, with a new version | a window of microseconds before a rename, said above |

Not covered here: a person's sign-in, signed requests, and limits on how often a caller may
write. Nothing records who asked about which domain: the counts behind the limits are kept in
memory for a minute, and the answers kept for 2 seconds hold names and records, never a caller.

## Who may do what

| grant | allows |
|---|---|
| `urn:cap:name:domain:read:{host}` | see one domain |
| `urn:cap:name:domain:write:{host}` | change its names |
| `urn:cap:name:domain:add` | add a domain |
| `urn:cap:name:domain:operate` | say that the resolver serves it |
| `urn:cap:name:console:address:{host}` | ask DNS where one host points |

The local operator holds the first two for each domain by name, never for all of them at once, so
the rules a signed-in owner will meet are the ones in use now. A caller over QUIC holds the first
two for the domains listed beside it. Each holds the last for each domain it reads and for the
resolver's host (`--resolver`), which a domain's setup compares them with; a caller with no
domain holds none.

## A look of your own

`--look DIR` gives the console a name, colors, a stylesheet and pictures: see
[`src/look.rs`](src/look.rs). A palette that is hard to read is refused at the start.

## Not here yet

Sign-in and roles, going live by itself once a domain's records are there, asking a domain's own
name servers, checking a domain again later, signed requests from
programs over HTTP (a program on another machine has the QUIC door), counts of use, removing a domain, and changing a resolver's domains without a restart.
A change to a domain of some thousands of names is slow, because the whole registry is checked.
`?description` gives a write as POST where the address takes PUT, and does not list the 409.

What people read here, and how it is checked: [ACCESSIBILITY.md](ACCESSIBILITY.md).
