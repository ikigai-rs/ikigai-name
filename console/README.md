# ikigai-name-console

Pages and an API for the owner of a domain of persistent names.

```sh
cargo run -p ikigai-name-console -- ~/srv/console --as ann
# ikigai-name-console: http://127.0.0.1:1072/ (this machine only; there is no sign-in yet)
```

⚠ **There is no sign-in yet.** Whoever reaches the door is taken for the operator, so it refuses
to listen on any address but this machine's own.

## What it does

- **Domains.** Add one, see the DNS record it needs, and see whether that record is there.
- **Names.** Add a name, point it somewhere else, retire it with a reason. A retired name answers
  410 and is never given out again.
- **A trial first.** Every change opens a page that says what happens now and what would happen
  after, before anything is written.
- **History and undo.** Every change is kept: who, when, before and after. An undo is a new
  change. Undoing the change that added a name retires it, because someone may have used it.
- **Open pages stay current.** A change made by a program, by another person or by hand in the
  file shows on every open page.

## The API

The API is the same resources the pages show. A browser gets a page; a program gets JSON.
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
| `/domain/name/{host}/export` | GET | the registry and the whole history |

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
```

Point the resolver at a domain with `--tenant {host}=DIR/domain/{host}`. The registry is the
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

### A name may be a row of a table

An entry such as `{"prefix": "id", "strategy": "redirect", "names": "exact", "table":
"urn:file:id.names.json"}` gives each name below `id` the answer of its row in
`DIR/domain/{host}/id.names.json` (the resolver's table of names). The console reads, changes,
tries and undoes those names exactly as it does names that are entries of their own, through
the same addresses and in the same history: a caller does not see which a name is. The export
does not carry a table's rows yet: it is the registry and the history. A
changed row is written to the table and the registry is left as it is. A table that is not a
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

## Who may do what

| grant | allows |
|---|---|
| `urn:cap:name:domain:read:{host}` | see one domain |
| `urn:cap:name:domain:write:{host}` | change its names |
| `urn:cap:name:domain:add` | add a domain |
| `urn:cap:name:domain:operate` | say that the resolver serves it |
| `urn:cap:name:console:address` | ask DNS where a domain points |

The local operator holds the first two for each domain by name, never for all of them at once, so
the rules a signed-in owner will meet are the ones in use now.

## A look of your own

`--look DIR` gives the console a name, colors, a stylesheet and pictures: see
[`src/look.rs`](src/look.rs). A palette that is hard to read is refused at the start.

## Not here yet

Sign-in and roles, proof that a domain is yours beyond its DNS address, signed requests from
programs, counts of use, removing a domain, and changing a resolver's domains without a restart.
A change to a domain of some thousands of names is slow, because the whole registry is checked.
`?description` gives a write as POST where the address takes PUT, and does not list the 409.

What people read here, and how it is checked: [ACCESSIBILITY.md](ACCESSIBILITY.md).
