# A person's page behind their permanent name

Design spike, 2026-12-29 (ledger #5449). A note only: nothing here is built. A person sends one
link, at their own permanent name. It opens a page that says who they are and shows one
credential that anyone can check. No Solid server is needed. The owner decided on 2026-12-29 that
this comes before the Solid server, because it is the first thing people outside the project
are meant to use.

The example below uses `https://iriref.org/p/sam` as the permanent name and `https://people.example`
as the host that serves pages. Both hosts are placeholders. Decision 1 picks the real ones.

## What exists today

- `ikigai-name` resolves a name three ways (`hosted`, `redirect`, `mirror`) and serves a hosted
  document in the representation asked for: Turtle as stored, the documentation page as HTML, and
  anything else through a transreptor chain (README, "One IRI, many representations").
- The documentation page (`src/docs.rs`) is the only HTML it writes. It works with scripts off,
  takes its stylesheet from `/-/style` because the door's default `Content-Security-Policy`
  (`default-src 'self'`) refuses inline style, and has three palettes held to the WCAG contrast
  floor by a test.
- Tenants by host (`--tenant`) give each host its own registry, files, caches and counts.
- A name can be retired but never released (README, "Retirement, never release").
- Counts are distinct names per month, readable only by the owner. Nothing about who asked is
  kept (README, "Active names").
- `ikigai-credential` issues and verifies Open Badges 3.0 credentials (VC 2.0, `eddsa-rdfc-2022`).
  Its status lists (ledger #4146) and its own credential page (ledger #4147) are planned, not built.

## 1. What serves the page

| Option | For | Against |
|---|---|---|
| A. `ikigai-name` serves a page from data the owner supplies | One source gives HTML, Turtle and JSON-LD through the negotiation that already exists. The escaping, palettes, tenancy and counting already exist and are tested. No new program to run | The names host would serve text from strangers. That is fixed by serving the page on a host of its own (section 4), not by another program |
| B. The page lives elsewhere and the name redirects to it | Costs nothing to build: a `redirect` namespace does it today | We cannot say what the page shows, so we cannot promise the credential is shown honestly, that it is accessible, or that it has no trackers. It is not "a page we offer" |
| C. A small page server mounted beside it | Separates the code | A second program with its own escaping, styles and counting, which repeats work A already has. The safety benefit comes from a separate *host*, and A gets that from tenancy |

**Recommendation: A, served on a host of its own, behind a 303 from the permanent name.**

- The permanent name, `https://iriref.org/p/sam`, names the *person*. A person is not a
  document, so the name answers `303 See Other` to the page host, the same way any `redirect`
  namespace answers today. The names host itself never serves a byte that a stranger wrote.
- The page host, `https://people.example/sam`, is a tenant of the same server. It serves one
  hosted document per person and negotiates it: HTML gives the page, Turtle gives the profile as
  stored, and JSON-LD comes through the transreptor.
- Moving the page later changes only the 303's target (section 6).

## 2. What the owner supplies

One directory per person in the page host's tenant, which is also what the owner (or the console,
later) edits:

```text
/srv/tenants/people.example/sam/profile.ttl        the one source
/srv/tenants/people.example/sam/picture.jpg        optional: JPEG, PNG or WebP, at most 512 KB
/srv/tenants/people.example/sam/credential-1.json  optional: one signed credential, byte for byte
```

`profile.ttl`, the worked example:

```turtle
@prefix schema: <https://schema.org/> .
@prefix pp:     <https://ikigai-rs.dev/ns/person-page#> .

<https://iriref.org/p/sam>
    a schema:Person ;
    schema:name "Sam Rivera" ;
    schema:description """I build tools for libraries and archives, and teach linked data to
people who catalog things for a living."""@en ;
    schema:image <https://people.example/sam/picture> ;
    schema:sameAs <https://github.com/samrivera> ,
                  <https://orcid.org/0000-0002-1825-0097> ,
                  <https://social.example/@sam> ;
    pp:credential <https://people.example/sam/credential/1> ;
    pp:indexable false .

<https://people.example/sam/picture>
    schema:description "Sam Rivera, smiling, outdoors"@en .
```

| Field | Rule |
|---|---|
| subject | the permanent name itself, so every representation says who it is about |
| `schema:name` | required, 1 to 100 characters, shown as the page's only `h1` |
| `schema:description` | optional, at most 600 characters, plain text with a language tag, which becomes the page's `lang`. Blank lines split paragraphs. Nothing else is interpreted |
| `schema:image` | optional, a file in the same directory. Its `schema:description` is required: it is the picture's text alternative. A picture with no description is refused when the profile is loaded |
| `schema:sameAs` | at most 8 links, `https:` only. The link text is the address itself, never text the owner writes (section 4) |
| `pp:credential` | at most 1 for now (decision 5), a file in the same directory |
| `pp:indexable` | optional, `false` unless the owner sets it `true` (section 5) |

The shape is a SHACL file shipped with the crate, and loading refuses a profile that does not
conform, naming the field and the rule, the same way a hosted git file is refused against its shape
today. `pp:` is a small vocabulary of two terms, hosted by ikigai-name like any other.

**Someone who asks for data instead of a page** gets the same facts and nothing more:

```sh
curl -L -H 'Accept: text/turtle' https://iriref.org/p/sam          # profile.ttl as stored
curl -L -H 'Accept: application/ld+json' https://iriref.org/p/sam  # the same graph as JSON-LD
curl -L https://people.example/sam/credential/1                    # the credential's bytes, unchanged
```

`-L` follows the 303, and the `Accept` header goes with it. Asking for `text/html`, or for
nothing in particular, gives the page.

## Resource map

| IRI | Who answers | What |
|---|---|---|
| `https://iriref.org/p/sam` | the names host, a `redirect` namespace with status 303 | the person. Answers `303` to `https://people.example/sam` |
| `https://people.example/sam` | the page host, a `hosted` namespace with the person face | the profile: HTML page, Turtle as stored, JSON-LD transrepted |
| `https://people.example/sam/picture` | the page host | the picture, with its media type checked against its first bytes |
| `https://people.example/sam/credential/1` | the page host | the credential exactly as supplied, `application/vc` (falls back to `application/ld+json` if the reader asks for it) |
| `https://people.example/-/style` | the page host | the stylesheet, one per theme, as for the documentation page |
| `urn:name:person` | a new face, internal | renders the page from the profile's Turtle, as `urn:name:docs` renders a vocabulary |
| `urn:name:stat:namespace:sam:period:{yyyy-mm}` | the existing counts | distinct names answered that month, for the owner only |

The rendered page at phone width (360 CSS pixels) and desktop width (1280 CSS pixels). These are
wireframes in the light palette's colors, not screenshots: nothing is built yet.

![The person page at phone width: picture, name, about, links, credential, footer, in one column](person-page/phone.svg)

![The person page at desktop width: picture, name, about and links on the left, the credential on the right](person-page/desktop.svg)

## 3. The credential

The page shows one credential the owner supplied, in four parts with their own `h3` headings,
always in this order and with this wording:

1. **What it says.** The achievement's name, the issuer's name, the date it was issued, its
   validity window, and what it attests and does not attest, all read from the credential. Who it
   was issued to is shown as "to this name" only when the credential's subject `id` is exactly the
   permanent name. Otherwise it says "to *the name in the credential*. This page cannot show that
   this is the same person."
2. **What was checked.** "This server checked the signature, that the key belongs to *issuer*, and
   the dates, on *date*." This is a check the server did make, when the profile was loaded,
   through `urn:credential:verify`, and the date is the date of that check. A credential that fails
   is never shown: the profile is refused when it is loaded, with the verifier's sentence.
3. **Not checked by this page.** "Whether *issuer* has withdrawn it." Status lists are not built
   (ledger #4146), so this line is always there now. Once they are built, it still stays, because
   the page is cached and a withdrawal can happen after it was rendered. The page never shows a
   check mark, a "valid" badge or the word "verified".
4. **Check it yourself.** A link to download the credential, its size, and its SHA-256, so a reader
   can see that what they downloaded is what the page describes. Then a short "How checking works"
   page in plain words.

**What "checked" means, in plain words** (the text of "How checking works"):

> A credential is a file the issuer signed. Checking it means three things: the file has not
> been changed since the issuer signed it; the key that signed it is one the issuer publishes as
> theirs; and today is inside the dates it is valid. It does not mean the issuer was right, that
> the person on this page is the person it was issued to (unless it was issued to this page's
> name), or that the issuer has not withdrawn it since.

**Checking it without trusting our server.** Our server's check is one opinion. The download
goes to any verifier the reader chooses. The page names two that `ikigai-credential` already tests
against in both directions (SpruceID's `ssi` and the Digital Credentials Consortium's verifier),
and these check the signature against the issuer's own published `did:web` key, not against
anything on our host. The in-browser Verify button that ledger #4147 plans (the verifier compiled
to WebAssembly, so nothing on our side learns who checked whom) can be added here later as an
enhancement. It still runs code we serve, so the page says so, and it never replaces the
download.

## 4. Safety

The page holds text, links and a picture from strangers, and the names host answers permanent
names for everyone. A bad page must not be able to hurt a name, a visitor or another person's page.

**A host of its own: yes.** Pages are served only on the page host, never on the names host.

- Browser rules (cookies, storage, permissions) are per origin. The names host and the console
  never share an origin with text a stranger wrote.
- If a page is ever reported for phishing, block lists act on a host. Losing the page host takes
  pages offline but every permanent name keeps answering. Decision 1 asks whether that host should
  be a registrable domain of its own rather than a subdomain, since some lists act on the whole
  domain.

**Escaped, everywhere.** Every value from the profile or the credential is text. It is
HTML-escaped (`&`, `<`, `>`, `"`, `'`) in element content and in quoted attributes, by the same
writer `src/docs.rs` uses. No value is ever placed in a script, a style, an event attribute or an
unquoted attribute.

**Never allowed** (refused when the profile is loaded, with a message naming the field):

- markup of any kind in text: no HTML, no Markdown, nothing interpreted;
- control characters, and the bidirectional override and isolate characters (U+202A to U+202E,
  U+2066 to U+2069), which can make text read differently from how it is stored;
- a link that is not `https:`, has a user name or password in it, or is longer than 2,000
  characters. `javascript:`, `data:` and `http:` are all refused;
- link text the owner writes. A link shows its own address, with its host in ASCII (punycode for
  non-ASCII hosts), so a link cannot say it goes somewhere it does not;
- a picture from another host (which could track visitors), an SVG picture (which can hold
  script), or a picture whose bytes do not match its type;
- a picture carrying location metadata (EXIF GPS). The message says how to remove it.

**Headers on every page-host answer:**

```text
Content-Security-Policy: default-src 'none'; style-src 'self'; img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'
X-Content-Type-Options: nosniff
Referrer-Policy: no-referrer
```

No script runs on the page at all until the Verify button is built, and it then gets
`script-src 'self'` and nothing else. Outbound links carry `rel="me ugc noopener"`, so other
sites can use them to confirm the person controls both, but search engines don't count them as
endorsements.

## 5. Privacy

- **Search engines.** A page is `noindex` unless its owner sets `pp:indexable true`: an
  `X-Robots-Tag: noindex` header and a `<meta name="robots">`. A person can share a link without
  being findable by name.
- **Taking it down.** The owner (or the operator, on the owner's request) withdraws the page. The
  page host's entry then answers `410 Gone` with a neutral sentence ("This page has been taken
  down by its owner"), and the person's directory is deleted. The permanent name stays the owner's,
  still redirecting to the page host and answering `410`, so it can never be handed to someone else
  who would then speak as them. Retiring the name itself is a separate, final step, only on the
  owner's request.
- **A copy may outlive it.** Pages are served with `Cache-Control: max-age=300`, so our caches and
  well-behaved caches forget within minutes. But a search engine's copy, a web archive, a
  screenshot, or a downloaded credential is outside our reach. This is said to the owner, in plain
  words, before a page is published, not after.
- **Visits are counted as the names server counts them**: a distinct name per month, for the
  owner only. Nothing about the visitor is stored: no cookies, no analytics, no address, no user
  agent. Everything the page loads comes from the page host, so no third party learns of a visit.
  `no-referrer` means a site the page links to is not told the visitor came from here.

## 6. Moving later

When the Solid server (`ikigai-solid`) exists, the profile can move into the person's pod. The
name does not change:

1. The person copies `profile.ttl`, the picture and the credential into their pod. The Turtle's
   subject is already the permanent name, so nothing in it is rewritten.
2. The owner changes the permanent name's 303 target from `https://people.example/sam` to the pod's
   profile document. That change is one registry edit, and the console can already make it.
3. The old page host's entry answers `301` to the pod for links that point at it directly.

The permanent name can be the person's WebID: Solid allows a WebID that answers 303 to its
profile document. Where the pod renders a page, our page host has nothing left to do.

## 7. Accessibility, to WCAG 2.2 AA

| Topic | Design |
|---|---|
| Headings | one `h1`, the person's name. `h2`s "About", "Links", "Credential". `h3`s for the credential's four parts. Landmarks: `header`, `main`, `footer`. Nothing is skipped (1.3.1, 2.4.6) |
| Picture text | the owner's description is required, and goes in `alt` (1.1.1). No picture means no `img`, not an empty frame |
| Language | `lang` from the description's language tag, `en` if it has none (3.1.1). A name is not wrapped in a different `lang` |
| Contrast, both themes | the documentation page's palettes, already held by a test using `ikigai-a11y`. Against the page background, light: text 17.40:1, muted 7.00:1, links 7.78:1, borders 4.54:1. Dark: 15.71:1, 8.29:1, 8.59:1, 4.93:1. High contrast answers to 7:1 (1.4.3, 1.4.11) |
| Links | underlined, not shown by color alone (1.4.1). Each link's text is its address, so its purpose is clear (2.4.4) |
| Without scripts | the whole page, including the theme chooser (a `GET` form with an Apply button, as on the documentation page) and "Check it yourself". Copy buttons, if added, are an enhancement over selectable text |
| Reflow and spacing | one column at 320 CSS pixels with no sideways scrolling (1.4.10). Text spacing overrides do not clip (1.4.12). At desktop width the reading and focus order is the phone's: left column, then right (1.3.2, 2.4.3) |
| Focus and targets | a visible focus outline in every theme, never hidden under anything (2.4.7, 2.4.11). Links and buttons at least 24 by 24 CSS pixels (2.5.8) |
| Motion | none. `prefers-reduced-motion` is honored anyway, as on the documentation page |

What is checked when it is built, and how, is build item 7.

## Decisions left for the owner

| # | Decision | Recommendation |
|---|---|---|
| 1 | Which hosts: where permanent names for people live (`iriref.org/p/…` or another), and whether the page host is a subdomain or a registrable domain of its own | A registrable domain of its own for pages, so that a block list acting on a whole domain cannot take permanent names with it |
| 2 | Who may have a page at first | Only people the project invites, added by the operator, until the console has sign-in and a way to report a page |
| 3 | Whether a page is indexable by default | No. `noindex` unless the owner sets `pp:indexable true` |
| 4 | Whether a credential may be issued to the permanent name itself. `ikigai-credential` says the subject is a `did:key` or a hashed email, "never an identifier we mint" | Allow it when the person asks: the person chose the name and wants their credentials joined to it. Keep the existing forms as the default |
| 5 | How many credentials a page shows | One, as asked. Several later, each in its own section, once the one is used |
| 6 | Whether the server checks the credential when the profile is loaded, and says so on the page with the date | Yes: it keeps a forged credential off our pages, and the page says only what was checked and when |
| 7 | The in-browser Verify button | Later, after ledger #4147 builds it. The download and an independent verifier come first, and they are enough |

## Build items, one pull request each

1. **The profile shape.** The `pp:` vocabulary, the SHACL shape, and loading that refuses a profile
   breaking any rule in sections 2 and 4, with a message per rule. Tests: one per refusal.
2. **The person face.** `urn:name:person` renders the page from the profile, with the escaping,
   headings, landmarks and wording above. A registry field `"face": "person"` on a hosted
   namespace selects it for `text/html`. Tests: the worked example's HTML, and a hostile profile
   that renders as text.
3. **The picture and the credential files.** Serve `picture` (type checked against its bytes,
   EXIF GPS refused, SVG refused) and `credential/{n}` byte for byte.
4. **The credential section.** Call `urn:credential:verify` when the profile is loaded, refuse a
   failing credential, and render the four parts with the check's date. Tests: a good credential,
   a tampered one, and one issued to another name.
5. **Page-host headers and privacy.** The CSP, `nosniff`, `no-referrer`, `X-Robots-Tag`, and
   `max-age=300` on the page host. Taking a page down answers `410` with the neutral sentence.
6. **The 303 from the permanent name.** Document and test a `redirect` namespace with status 303
   whose target is a page host, with `Accept` honored after the redirect (an end-to-end test
   through the standalone server with two tenants).
7. **Accessibility evidence.** Extend ACCESSIBILITY.md for the page, run axe-core and a keyboard
   pass on the built page in light, dark and high contrast at 320 and 1280 CSS pixels, and run
   VoiceOver and NVDA, recording each result.
8. **The owner's guide.** A short page for people: what to put in `profile.ttl`, what the page
   shows, what "checked" means, how to take it down, and that copies may outlive it.

## Not decided here

- Sign-in for owners editing their own page, and reporting a page. Both belong to the console.
- Several credentials, and showing badges' images.
- How the page host is named in the operator's own DNS and TLS setup.
