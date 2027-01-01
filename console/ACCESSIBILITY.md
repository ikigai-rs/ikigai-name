# Accessibility of the names console

What the console writes that people read, the rules it follows, how it is checked, and how to
report a barrier. It is not a conformance claim.

| Field | Value |
|---|---|
| Target | WCAG 2.2 Level AA |
| Status | Evaluation in progress. No conformance claim. |
| Owner | the maintainers of this repository |
| Report a barrier | [a GitHub issue](https://github.com/ikigai-rs/ikigai-name/issues/new?labels=accessibility) with the `accessibility` label |
| Last reviewed | 2027-01-01 |

## What people read

- **Pages**: domains, one domain, one name, a trial, trying a name, the history, one change, the
  setup, and the error page.
- **The setup page** says three steps in a table, each in words, with what to do: done; missing
  (add the record below); wrong, with what DNS holds, each value in quotation marks and hidden
  characters shown as `?` (change it, or remove it and add the record below; a TXT record reached
  through a CNAME says the CNAME was found); not known, in one sentence (DNS did not answer in
  time, or refused); too long (the name passes DNS's 253 characters); or not checked because DNS
  was asked too often (with the seconds to wait). The records to add are a table of type, name,
  and value, plain text to select and copy; when it is not known whether the domain is a zone's
  top, both choices are rows, a fourth column says when to add each, and a sentence says which
  applies when. One sentence says what to type where a DNS service adds the domain by itself.
  Nothing on it is said by color alone.
- **Export** on History is a link labeled “Download the domain and its history (tar archive)”.
  The resource description says “Download the registry, tables, documents and history as a tar
  archive. JSON includes only the domain record, registry and history.” Its action says “a copy
  of the domain”. If a file cannot be included, the refusal names its kind (table, document,
  status file or shape), its IRI, the namespace and the domain. For example, “The table
  "urn:file:id.names.json" for "id" could not be read. Check the file in id.example.org and
  try the export again.” The file's contents are never quoted.
- **Refusals**: a form refused at its trial comes back filled in, with the reason at the field and
  above the form.
- **Terminal text**: the start line, the usage, and why it did not start. With `--quic`, a second
  start line names the QUIC address and the door's certificate fingerprint, and each caller the
  door refuses gets one line on standard error that says why (`the certificate … is not in
  clients.json`), in words, with no color and no symbol carrying meaning.

## The rules

- Every page works without script and without a pointer. Script updates a page in place.
- One `h1`, landmarks with their own names, a skip link, and tables with header cells.
- State is said in words, never by color alone, and a refusal is a sentence, not a code.
- Colors are ikigai-ui's fifteen tokens. A look whose text or control borders fall below the WCAG
  contrast floor is refused at the start. Light, dark and high contrast.
- Pages and forms fit at 320 CSS pixels without sideways scrolling. The redirect choices use
  short labels. The hint below them explains the default, permanent moves and form posts.
- Pictures are decoration and have empty alternative text.

## How it is checked

| Check | Result | Evidence |
|---|---|---|
| axe-core, every page, light | Pass | `console/tests/browser/console.mjs`, axe-core 4.13.0, Playwright 1.64.0, Chromium 156.0.8078.4, 2027-01-01 UTC |
| axe-core, one domain, dark and high contrast | Pass | the same run |
| Reflow at 320 and 375 CSS px in Verdana (WCAG 1.4.10) | Pass | `tests/browser/console.mjs`, same run. All 26 states at each width, including the refused form, late save and 404, fit without sideways scrolling in the page, forms or fields. Controls fit their containers and selects fit their longest option. |
| Download from History with Tab and Enter | Pass | `tests/browser/console.mjs`, same run in Chromium 156.0.8078.4 |
| A refusal names the unreadable file and a next step | Pass | `tests/console.rs`, `an_unreadable_table_or_document_refuses_the_whole_export_by_name` |
| Add a domain and change a name with script off | Pass | the same run |
| An open page shows another writer's change | Pass | the same run; `tests/console.rs` |
| Palettes meet the contrast floor | Pass | ikigai-ui's palette check at the start; `tests/console.rs` |
| Typed text is never read as markup | Pass | `tests/console.rs` |
| A DNS answer is never read as markup, and a long one is cut | Pass | `tests/dns.rs`, `a_wrong_record_says_what_was_found_escaped_and_bounded` |
| The setup page says each state in words | Pass | `tests/dns.rs`: missing, wrong, not known yet, set up, and asked too often |
| Hidden characters in a DNS answer are shown, and each value is quoted | Pass | `dns::tests::hidden_characters_are_shown_as_marks`; `tests/dns.rs`, `the_proof_is_compared_exactly_after_forty_other_records` |
| The setup page says what to do in each state, in words | Pass | `tests/dns.rs`: `a_failed_question_is_not_known_never_missing`, `a_txt_record_reached_through_a_cname_is_not_accepted`, `a_name_too_long_for_its_proof_is_said_so_and_never_asked`, `a_failed_soa_question_leaves_the_top_not_known_and_shows_both_choices` |
| axe-core on the setup page | Pass | `tests/browser/console.mjs`, same run on 2027-01-01 UTC |
| Keyboard only, every task | Blocked | no person has done it yet |
| VoiceOver, NVDA, Orca | Blocked | no person has used a screen reader on it yet |
| 200% text and 400% zoom | Blocked | no person has done it yet |

**No screen reader has been used on these pages.**

## Known limitations

- An open page that updates itself does not say so aloud, on purpose: it would interrupt.
- `--look` can replace the stylesheet. The contrast check covers its palettes, not colors its
  stylesheet sets by itself.
- A change shows its time in UTC only.
