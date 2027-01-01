//! Claiming and administering namespaces.
//!
//! ## Two authorities, deliberately different
//!
//! An unclaimed prefix has no owner, so it cannot be gated by its own
//! administrative capability — nobody holds one yet. Claiming and administering
//! are therefore separate authorities:
//!
//! | capability | grants |
//! |---|---|
//! | [`CAP_CLAIM`] | may become a tenant at all — create a namespace nobody holds |
//! | the namespace's `owner` | owns that namespace: may change how it resolves, or retire it |
//!
//! An operator hands out the first sparingly (it is the signup gate). The second
//! is whatever the registry records as [`Namespace::owner`]: by default
//! `urn:cap:name:admin:<prefix>` ([`admin_scope`]), which is handed automatically
//! to whoever claimed the prefix, or another scope in that family, for an operator
//! provisioning a namespace on someone else's behalf. Once a different owner is
//! recorded, the default scope confers nothing over that namespace.
//!
//! Both actions declare the **wildcard** form in `requires`, which is the coarse
//! floor the kernel enforces — "holds some grant under this family". The exact
//! grant is checked here, at invocation, because only this code knows which
//! namespace the request names and what the registry says owns it. That is the
//! parameterized-ACL shape used for filesystem and network scopes.
//!
//! ## A prefix never begins with `-`
//!
//! The prefix is the last segment of `urn:cap:name:admin:<prefix>`, which is one
//! of the two positions core RESERVES for exclusions ([`is_deny_scope`]: a rule
//! beginning with `-`). So `-acme` would be administered by
//! `urn:cap:name:admin:-acme`, a token core keeps through every narrowing and
//! never grants: the claimant would own a namespace nobody, not even they, could
//! ever administer, and the refusal would read as a puzzling `Denied` naming the
//! very token they hold. Both faces refuse such a prefix up front instead, as an
//! [`Error::InvalidArgument`] that says why, before any capability check, and a
//! registry file holding one is refused whole ([`ClaimError::ReservedPrefix`]). For
//! the same reason a claim refuses an `owner` that no capability could use: one
//! that is deny-shaped, or that is outside the family the kernel's floor admits.
//!
//! ## Retirement, not release
//!
//! There is no way to free a prefix. See [`Strategy::Retired`]: handing a used
//! prefix to a new owner would let them answer for IRIs the previous owner
//! minted, which is the one failure a permanence service must not have.

use crate::registry::{
    ClaimError, Names, Namespace, RedirectStatus, Registry, Repository, Rule, Strategy,
};
use crate::resolution::{unclaimed, visible};
use crate::rules::STATUS_CHOICES;
use crate::{load_versioned, REGISTRY_IRI};
use ikigai_core::{
    is_deny_scope, ActionSpec, ArgRef, ArgSpec, AsyncFnEndpoint, Capability, ContentId,
    Description, Error, Invocation, InvokeFuture, Iri, ReprType, Representation, Request, Result,
    Verb,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The capability permitting a *new* namespace to be claimed — the signup gate.
pub const CAP_CLAIM: &str = "urn:cap:name:claim";

/// The wildcard form of the per-namespace administrative capability, as declared
/// in `requires`. The exact grant is the namespace's [`Namespace::owner`].
pub const CAP_ADMIN_ANY: &str = "urn:cap:name:admin:*";

/// What every administrative capability begins with: the family [`CAP_ADMIN_ANY`] names.
const ADMIN_FAMILY: &str = "urn:cap:name:admin:";

const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
const TEXT_PLAIN_UTF8: &str = "text/plain;charset=utf-8";

fn text_plain_utf8() -> ReprType {
    ReprType::new("text/plain").with_param("charset", "utf-8")
}

/// The capability that administers a namespace unless its claim named another: what a
/// claim records as its [`Namespace::owner`] by default.
pub fn admin_scope(prefix: &str) -> String {
    format!("{ADMIN_FAMILY}{prefix}")
}

/// Require the capability that owns `prefix`, and answer where the registry holds it.
/// `doing` begins the refusal: `name: {doing} "x" needs <capability>`.
///
/// The kernel has already enforced the wildcard floor; this is the half that
/// distinguishes one tenant from another, so **omitting it would let any tenant
/// administer any namespace**.
///
/// A namespace the caller may not see is treated as one nobody claims, and a name
/// nobody claims needs its default scope, so the answer is the same for both and a
/// private namespace cannot be found by asking to administer it.
pub(crate) fn require_admin(
    registry: &Registry,
    capability: &Capability,
    prefix: &str,
    doing: &str,
) -> Result<usize> {
    let at = registry
        .namespaces
        .iter()
        .position(|ns| ns.prefix == prefix && visible(ns, capability));
    let scope = at.map_or_else(
        || admin_scope(prefix),
        |at| registry.namespaces[at].owner.clone(),
    );
    if !capability.allows(&scope) {
        return Err(Error::Denied(
            format!("name: {doing} {prefix:?} needs `{scope}`").into(),
        ));
    }
    at.ok_or_else(|| unclaimed(prefix, None))
}

fn required(inv: &Invocation<'_>, name: &'static str) -> Result<String> {
    let value = inv
        .inline_str(name)
        .map_err(|_| Error::MissingArgument(name.to_string()))?
        .trim()
        .to_string();
    if value.is_empty() {
        return Err(Error::MissingArgument(name.to_string()));
    }
    Ok(value)
}

/// The `prefix` argument, with the piped-`content` fallback every mutating
/// pipeline citizen offers: `echo acme | sink urn:name:claim strategy=…` names
/// the prefix on the pipe, and a top-level `sink`'s body lands the same way.
/// `prefix` by name wins when both are present.
fn prefix_arg(inv: &Invocation<'_>) -> Result<String> {
    let value = inv
        .inline_str("prefix")
        .or_else(|_| inv.inline_str("content"))
        .map_err(|_| Error::MissingArgument("prefix".into()))?
        .trim()
        .to_string();
    if value.is_empty() {
        return Err(Error::MissingArgument("prefix".into()));
    }
    refuse_reserved_prefix(&value)?;
    Ok(value)
}

/// Refuse a prefix that begins with `-` (see the module docs).
///
/// Exactly the reserved position and no more: a `-` anywhere else (`acme-corp`,
/// `acme/-draft`, `/-acme`) lands past it in `urn:cap:name:admin:<prefix>`, so
/// the scope is an ordinary grant and the namespace is administrable.
pub(crate) fn refuse_reserved_prefix(prefix: &str) -> Result<()> {
    if prefix.starts_with('-') {
        return Err(Error::InvalidArgument {
            name: "prefix".into(),
            detail: format!(
                "a namespace prefix cannot begin with `-`: its administrative capability \
                 `{}` would be an exclusion (a deny-shaped scope), which no grant can \
                 satisfy, so nobody could ever administer {prefix:?}",
                admin_scope(prefix)
            ),
        });
    }
    Ok(())
}

/// Refuse an `owner` no capability could administer with. An exclusion is never
/// granted, and the kernel's floor admits only a capability holding something under
/// [`ADMIN_FAMILY`], so anything outside it would be recorded and never usable.
fn refuse_unusable_owner(owner: &str) -> Result<()> {
    let detail = if is_deny_scope(owner) {
        format!(
            "`{owner}` is an exclusion (a deny-shaped capability scope), not a grant; \
             no capability can ever satisfy it, so it cannot own a namespace"
        )
    } else if owner
        .strip_prefix(ADMIN_FAMILY)
        .is_none_or(|name| name.is_empty())
    {
        format!(
            "{owner:?} cannot administer a namespace: an owner is a capability that \
             begins `{ADMIN_FAMILY}` and goes on to name something, such as \
             `{ADMIN_FAMILY}staff`; leave it out to use the namespace's own"
        )
    } else {
        return Ok(());
    };
    Err(Error::InvalidArgument {
        name: "owner".into(),
        detail,
    })
}

/// The `content` input every mutating action declares: the prefix, when piped.
fn content_spec() -> ArgSpec {
    ArgSpec::new("content")
        .summary("the prefix, when piped or sent as the body (the fallback for `prefix`)")
        .optional()
        .class(XSD_STRING)
}

/// Build the strategy named by `strategy=`, reading whichever companion
/// argument that choice requires.
fn strategy_from_args(inv: &Invocation<'_>) -> Result<Strategy> {
    let named = required(inv, "strategy")?;
    match named.as_str() {
        "hosted" => Ok(Strategy::Hosted {
            source: required(inv, "source")?,
            names: names_arg(inv, "write any, exact or terms")?.unwrap_or_default(),
            documents: match inv.inline_str("documents") {
                Ok(value) => serde_json::from_str(value).map_err(|e| Error::InvalidArgument {
                    name: "documents".into(),
                    detail: format!("write a JSON list of document names: {e}"),
                })?,
                Err(_) => Vec::new(),
            },
        }),
        "redirect" => {
            let names = names_arg(inv, "a redirect's names are any or exact")?;
            // With `names=exact` there may be no target: a name with no row and no rule
            // is then not held. The strategy's own check refuses a missing one otherwise.
            let target = match names {
                Some(Names::Exact) => inv
                    .inline_str("target")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default(),
                _ => required(inv, "target")?,
            };
            Ok(Strategy::Redirect {
                target,
                status: status_arg(inv)?,
                rules: rules_arg(inv)?,
                table: table_arg(inv),
                names: names.unwrap_or_default(),
            })
        }
        "mirror" => Ok(Strategy::Mirror {
            origin: required(inv, "origin")?,
        }),
        "content" => Ok(Strategy::Content {
            entries: serde_json::from_str(&required(inv, "entries")?).map_err(|e| {
                Error::InvalidArgument {
                    name: "entries".into(),
                    detail: format!(
                        "write a JSON object from each name to {{\"cid\": …}}, with an \
                         optional \"media-type\": {e}"
                    ),
                }
            })?,
        }),
        // Retirement is reached through Delete, never by setting a strategy —
        // so it cannot be arrived at by a typo in an ordinary update.
        "retired" => Err(Error::InvalidArgument {
            name: "strategy".into(),
            detail: "retire a namespace with the Delete verb, not by setting a strategy".into(),
        }),
        other => Err(Error::InvalidArgument {
            name: "strategy".into(),
            detail: format!("unknown strategy {other:?} (hosted, redirect, mirror, content)"),
        }),
    }
}

/// The optional `names`: `None` when the call leaves it out.
fn names_arg(inv: &Invocation<'_>, choices: &str) -> Result<Option<Names>> {
    let Ok(value) = inv.inline_str("names") else {
        return Ok(None);
    };
    serde_json::from_value(serde_json::Value::String(value.trim().to_string()))
        .map(Some)
        .map_err(|_| Error::InvalidArgument {
            name: "names".into(),
            detail: choices.into(),
        })
}

/// The optional `table` of a redirect: the IRI of its table of names. Empty, as left
/// out, names none; the strategy's own check refuses one that is not an IRI.
fn table_arg(inv: &Invocation<'_>) -> Option<String> {
    inv.inline_str("table")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Refuse an update that would silently drop the table or `names: exact` the held
/// redirect entry sets, whatever strategy it names: a Sink replaces the strategy whole,
/// and without them a name the table retires, or one it does not hold, would redirect
/// again, now or after a later update back to `redirect`. Naming the field with an
/// explicit value (`table=` empty, `names=any`) drops it.
fn refuse_dropped_table(held: &Strategy, inv: &Invocation<'_>, prefix: &str) -> Result<()> {
    let Strategy::Redirect { table, names, .. } = held else {
        return Ok(());
    };
    let named = inv.inline_str("strategy").map(str::trim).unwrap_or("");
    if let (Some(iri), Err(_)) = (table, inv.inline_str("table")) {
        let how = if named == "redirect" {
            format!("Send table={iri} to keep it, or table= with no value to drop it")
        } else {
            format!(
                "A {named} namespace has no table: send table= with no value to drop it \
                 and change the strategy"
            )
        };
        return Err(Error::InvalidArgument {
            name: "table".into(),
            detail: format!(
                "the namespace {prefix:?} reads its names from the table {iri}, and this \
                 update names no table, so it would drop the table and every name it retires \
                 would redirect again; nothing was written. {how}"
            ),
        });
    }
    if *names == Names::Exact && inv.inline_str("names").is_err() {
        let how = if named == "redirect" {
            "Send names=exact to keep it, or names=any to drop it"
        } else {
            "Send names=any to drop it and change the strategy"
        };
        return Err(Error::InvalidArgument {
            name: "names".into(),
            detail: format!(
                "the namespace {prefix:?} holds only the names its table and rules hold \
                 (names=exact), and this update leaves names out, so every other name would \
                 redirect to the target; nothing was written. {how}"
            ),
        });
    }
    Ok(())
}

/// The `entries` of a content namespace.
fn entries_spec() -> ArgSpec {
    ArgSpec::new("entries")
        .summary(
            "content: a JSON object from each full name to {\"cid\": …}, with an optional \
             \"media-type\"",
        )
        .optional()
        .class(XSD_STRING)
}

/// The optional `status` of a redirect. Absent means the default, because setting a
/// strategy replaces the old one whole.
fn status_arg(inv: &Invocation<'_>) -> Result<RedirectStatus> {
    let Ok(raw) = inv.inline_str("status") else {
        return Ok(RedirectStatus::default());
    };
    raw.trim()
        .parse()
        .ok()
        .and_then(RedirectStatus::new)
        .ok_or_else(|| Error::InvalidArgument {
            name: "status".into(),
            detail: format!("{raw:?} is not one of {STATUS_CHOICES}"),
        })
}

/// The optional `rules` of a redirect, as the JSON list the registry holds. They are
/// checked with the rest of the strategy, by the same rule a file is held to.
fn rules_arg(inv: &Invocation<'_>) -> Result<Vec<Rule>> {
    let Ok(raw) = inv.inline_str("rules") else {
        return Ok(Vec::new());
    };
    serde_json::from_str(raw).map_err(|e| Error::InvalidArgument {
        name: "rules".into(),
        detail: format!("not a JSON list of rules: {e}"),
    })
}

fn status_spec() -> ArgSpec {
    ArgSpec::new("status")
        .summary("redirect: the status, one of 301, 302, 303, 307, 308; 302 if absent")
        .optional()
        .class(XSD_STRING)
}

/// The optional `repository` of a hosted or mirror namespace, as the JSON object the
/// registry holds. It is checked with the rest of the entry, by the rule a file is held to.
fn repository_arg(inv: &Invocation<'_>) -> Result<Option<Repository>> {
    let Ok(raw) = inv.inline_str("repository") else {
        return Ok(None);
    };
    serde_json::from_str(raw)
        .map(Some)
        .map_err(|e| Error::InvalidArgument {
            name: "repository".into(),
            detail: format!(
                "not a JSON object with url, branch, path, shape and an optional private: {e}"
            ),
        })
}

fn repository_spec() -> ArgSpec {
    ArgSpec::new("repository")
        .summary(
            "hosted or mirror: the git repository it is served from, as a JSON object with url, \
             branch, path, shape and an optional private; its source or origin names \
             urn:name:git:{prefix}. A token never goes here",
        )
        .optional()
        .class(XSD_STRING)
}

fn names_spec() -> ArgSpec {
    ArgSpec::new("names")
        .summary(
            "which names to answer; omitted means any. hosted: any, exact or terms; redirect: \
             any or exact, where exact needs no target and a name with no row and no rule is \
             not held",
        )
        .one_of(["any", "exact", "terms"])
        .optional()
        .class(XSD_STRING)
}

fn table_spec() -> ArgSpec {
    ArgSpec::new("table")
        .summary(
            "redirect: the IRI of the table of names the kernel reads, e.g. \
             urn:file:acme.names.json; an update to a namespace that has one must name it \
             again, or send it empty to drop it",
        )
        .optional()
        .class(XSD_STRING)
}

fn rules_spec() -> ArgSpec {
    ArgSpec::new("rules")
        .summary(
            "redirect: the rewrite rules, as a JSON list of objects with match, target and an \
             optional status",
        )
        .optional()
        .class(XSD_STRING)
}

/// Conditionally replace the registry through its backing store (see
/// [`REGISTRY_IRI`]). The comparison belongs at the Sink, not in a second read
/// here: a read followed by an unconditional write would still race. Propagate
/// Conflict unchanged, and never retry an edit based on stale data.
async fn store(inv: &Invocation<'_>, registry: &Registry, expected: ContentId) -> Result<()> {
    let iri = Iri::parse(REGISTRY_IRI).map_err(|e| Error::Endpoint(format!("name: {e}")))?;
    let body =
        serde_json::to_vec_pretty(registry).map_err(|e| Error::Endpoint(format!("name: {e}")))?;
    inv.issue(
        Request::new(Verb::Sink, iri)
            .with_arg("content", ArgRef::Inline(body))
            .with_arg(
                "if-match",
                ArgRef::Inline(expected.to_string().into_bytes()),
            ),
    )
    .await?;
    Ok(())
}

fn claim_error(prefix: &str, error: ClaimError) -> Error {
    match error {
        ClaimError::Empty => Error::InvalidArgument {
            name: "prefix".into(),
            detail: "a namespace prefix cannot be empty".into(),
        },
        // Not InvalidArgument: the prefix is well-formed, it simply belongs to
        // someone else. A caller retrying with the same input will always fail,
        // and the message names the claim standing in the way.
        ClaimError::Overlaps(existing) => Error::Denied(
            format!("name: {prefix:?} overlaps the claimed namespace {existing:?}").into(),
        ),
        bad @ ClaimError::ReservedPrefix => Error::InvalidArgument {
            name: "prefix".into(),
            detail: bad.to_string(),
        },
        bad @ ClaimError::BadStatus(_) => Error::InvalidArgument {
            name: "status".into(),
            detail: format!("the namespace {prefix:?}: {bad}"),
        },
        ClaimError::BadTable(ref why) => Error::InvalidArgument {
            // The clause says which of the three it is about.
            name: if why.starts_with("a redirect's names") {
                "names"
            } else if why.starts_with("its table") {
                "table"
            } else {
                "target"
            }
            .into(),
            detail: format!("the namespace {prefix:?}: {error}"),
        },
        bad @ ClaimError::BadContent(_) => Error::InvalidArgument {
            name: "entries".into(),
            detail: format!("the namespace {prefix:?}: {bad}"),
        },
        bad @ ClaimError::BadNames(_) => Error::InvalidArgument {
            name: "names".into(),
            detail: format!("the namespace {prefix:?}: {bad}"),
        },
        bad @ ClaimError::BadRepository(_) => Error::InvalidArgument {
            name: "repository".into(),
            detail: format!("the namespace {prefix:?}: {bad}"),
        },
        bad @ ClaimError::BadDelegation(_) => Error::InvalidArgument {
            name: "recovery".into(),
            detail: format!("the namespace {prefix:?}: {bad}"),
        },
        bad @ ClaimError::BadUpstream(_) => Error::InvalidArgument {
            name: "upstream".into(),
            detail: format!("the namespace {prefix:?}: {bad}"),
        },
        bad @ (ClaimError::BadRule { .. } | ClaimError::NotARuleList(_)) => {
            Error::InvalidArgument {
                name: "rules".into(),
                detail: format!("the namespace {prefix:?}: {bad}"),
            }
        }
    }
}

fn ok(message: String) -> Representation {
    Representation::new(text_plain_utf8(), message.into_bytes())
}

/// `urn:name:claim` — claim a namespace nobody holds.
pub fn claim() -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("claim", |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        Box::pin(async move {
            let prefix = prefix_arg(inv)?;
            let strategy = strategy_from_args(inv)?;
            let repository = repository_arg(inv)?;
            // `owner` is optional so the ordinary case needs no ceremony: the
            // claimant becomes the administrator. An operator provisioning on
            // someone else's behalf can name a different one, and from then on
            // only that one administers it.
            let owner = inv
                .inline_str("owner")
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| admin_scope(&prefix));
            refuse_unusable_owner(&owner)?;

            let (mut registry, token) = load_versioned(inv).await?;
            registry
                .claim(Namespace {
                    prefix: prefix.clone(),
                    owner: owner.clone(),
                    strategy,
                    repository,
                    public: true,
                    recovery: None,
                    head: None,
                })
                .map_err(|e| claim_error(&prefix, e))?;
            store(inv, &registry, token).await?;
            Ok(ok(format!("claimed {prefix}\t{owner}\n")))
        })
    })
    .with_description(
        Description::new("claim")
            .title("Claim a namespace")
            .summary(
                "Claims a prefix nobody holds and records how it resolves. Refused if any \
                 claimed prefix contains it or it contains one — including retired prefixes, \
                 which stay claimed forever so a later owner can never answer for an earlier \
                 owner's IRIs.",
            )
            .action(
                ActionSpec::new(Verb::Sink)
                    .summary("claim a prefix and set how it resolves")
                    .requires(CAP_CLAIM)
                    .input(
                        ArgSpec::new("prefix")
                            .summary(
                                "the prefix to claim, e.g. resmud; never beginning with `-` \
                                 (piped content is the fallback)",
                            )
                            .class(XSD_STRING),
                    )
                    .input(content_spec())
                    .input(
                        ArgSpec::new("strategy")
                            .summary("how it resolves")
                            .one_of(["hosted", "redirect", "mirror", "content"])
                            .class(XSD_STRING),
                    )
                    .input(
                        ArgSpec::new("source")
                            .summary("hosted: the resource the documents are read from")
                            .optional()
                            .class(XSD_STRING),
                    )
                    .input(
                        ArgSpec::new("target")
                            .summary("redirect: where the owner serves it; optional with names=exact")
                            .optional()
                            .class(XSD_STRING),
                    )
                    .input(status_spec())
                    .input(rules_spec())
                    .input(repository_spec())
                    .input(names_spec())
                    .input(table_spec())
                    .input(ArgSpec::new("documents").summary("hosted: additional document names, as a JSON list of full paths or claimed IRIs").optional().class(XSD_STRING))
                    .input(
                        ArgSpec::new("origin")
                            .summary("mirror: the source of truth this copy tracks")
                            .optional()
                            .class(XSD_STRING),
                    )
                    .input(entries_spec())
                    .input(
                        ArgSpec::new("owner")
                            .summary(
                                "the capability that will administer it, under \
                                 urn:cap:name:admin: (defaults to the claimant's)",
                            )
                            .optional()
                            .class(XSD_STRING),
                    )
                    .output(TEXT_PLAIN_UTF8),
            ),
    )
}

/// The registry keeps only the reason. Keep one previous entry per retirement
/// in this endpoint, so an undo can never supply a replacement target. Match
/// the whole tombstone as well as the tenant before using that history.
struct Retirement {
    before: Namespace,
    retired: Namespace,
    at: Option<String>,
}

impl Retirement {
    fn restore(&self, inv: &Invocation<'_>, token: &ContentId) -> Result<Namespace> {
        let prefix = &self.retired.prefix;
        let since = self
            .at
            .as_ref()
            .map(|at| format!(" since {at}"))
            .unwrap_or_default();
        if inv.inline_str("strategy").map(str::trim).ok() != Some("undo")
            || inv.inline_str("if-match").ok() != Some(token.to_string().as_str())
        {
            return Err(Error::Conflict(format!(
                "name: {prefix:?} is retired{since}. Nothing was written. To restore its previous \
                 entry, read {REGISTRY_IRI} again and send strategy=undo with if-match set to \
                 its current content ID. Then make changes separately."
            )));
        }
        if inv
            .request
            .args
            .keys()
            .any(|key| !matches!(key.as_str(), "prefix" | "content" | "strategy" | "if-match"))
        {
            return Err(Error::InvalidArgument {
                name: "strategy".into(),
                detail: format!(
                    "name: {prefix:?} is retired{since}. Nothing was written. Send strategy=undo \
                    with if-match alone for this prefix, then make changes separately."
                ),
            });
        }
        Ok(self.before.clone())
    }
}

/// `urn:name:admin` — change how a namespace resolves or undo a retirement
/// (Sink), or retire it (Delete).
pub fn admin() -> AsyncFnEndpoint {
    let retirements = Arc::new(Mutex::new(HashMap::new()));
    AsyncFnEndpoint::new("admin", move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        let retirements = Arc::clone(&retirements);
        Box::pin(async move {
            let prefix = prefix_arg(inv)?;
            let (mut registry, token) = load_versioned(inv).await?;
            let at = require_admin(&registry, inv.capability, &prefix, "administering")?;
            let entry = &mut registry.namespaces[at];
            let key = (
                crate::tenant::tenant_of(inv.capability).map(str::to_owned),
                prefix.clone(),
            );

            if let Strategy::Retired { reason } = &entry.strategy {
                if inv.request.verb == Verb::Delete {
                    return Ok(ok(format!("retired {prefix}\t{reason}\n")));
                }
                let saved: Option<Arc<Retirement>> = retirements.lock().unwrap().get(&key).cloned();
                let Some(saved) = saved.filter(|saved| saved.retired == *entry) else {
                    return Err(Error::Conflict(format!(
                        "name: {prefix:?} is retired. Nothing was written. This endpoint has no \
                         previous entry to restore. Ask the operator to undo the retirement \
                         from registry history."
                    )));
                };
                *entry = saved.restore(inv, &token)?;
                store(inv, &registry, token).await?;
                // A new retirement may already have followed this undo.
                let mut history = retirements.lock().unwrap();
                if history.get(&key).is_some_and(|current| Arc::ptr_eq(current, &saved)) {
                    history.remove(&key);
                }
                return Ok(ok(format!("updated {prefix}\n")));
            }

            if inv.inline_str("strategy").map(str::trim).ok() == Some("undo") {
                return Err(Error::Conflict(format!(
                    "name: {prefix:?} is active. There is no retirement to undo. Nothing was written."
                )));
            }
            if inv.request.verb == Verb::Delete {
                let before = entry.clone();
                let reason = inv
                    .inline_str("reason")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|_| "withdrawn".to_string());
                entry.strategy = Strategy::Retired { reason: reason.clone() };
                entry.repository = None;
                entry.recovery = None;
                entry.head = None;
                let saved = Retirement {
                    before,
                    retired: entry.clone(),
                    at: crate::history::now_utc(inv),
                };
                store(inv, &registry, token).await?;
                retirements.lock().unwrap().insert(key, Arc::new(saved));
                return Ok(ok(format!("retired {prefix}\t{reason}\n")));
            }

            if inv.request.args.contains_key("if-match")
                && inv.inline_str("if-match")? != token.to_string()
            {
                return Err(Error::Conflict(format!(
                    "name: {REGISTRY_IRI} changed. Nothing was written. Read it again before updating {prefix:?}."
                )));
            }
            refuse_dropped_table(&entry.strategy, inv, &prefix)?;
            entry.strategy = strategy_from_args(inv)?;
            entry.repository = repository_arg(inv)?;
            entry.check().map_err(|e| claim_error(&prefix, e))?;
            store(inv, &registry, token).await?;
            Ok(ok(format!("updated {prefix}\n")))
        })
    })
    .with_description(
        Description::new("admin")
            .title("Administer a claimed namespace")
            .summary(
                "Sink changes how a namespace resolves; Delete retires it. Both need the \
                 capability the registry records as that namespace's owner.",
            )
            .action(
                ActionSpec::new(Verb::Sink)
                    .summary("change how this namespace resolves")
                    .requires(CAP_ADMIN_ANY)
                    .input(
                        ArgSpec::new("prefix")
                            .summary("the namespace to administer (piped content is the fallback)")
                            .class(XSD_STRING),
                    )
                    .input(content_spec())
                    .input(
                        ArgSpec::new("strategy")
                            .summary("how it should resolve, or undo to restore the entry this endpoint retired")
                            .one_of(["hosted", "redirect", "mirror", "content", "undo"])
                            .class(XSD_STRING),
                    )
                    .input(
                        ArgSpec::new("if-match")
                            .summary("registry-source content ID to match before updating, required for undo")
                            .optional()
                            .class(XSD_STRING),
                    )
                    .input(
                        ArgSpec::new("source")
                            .summary("hosted: the resource the documents are read from")
                            .optional()
                            .class(XSD_STRING),
                    )
                    .input(
                        ArgSpec::new("target")
                            .summary("redirect: where the owner serves it; optional with names=exact")
                            .optional()
                            .class(XSD_STRING),
                    )
                    .input(status_spec())
                    .input(rules_spec())
                    .input(repository_spec())
                    .input(names_spec())
                    .input(table_spec())
                    .input(ArgSpec::new("documents").summary("hosted: additional document names, as a JSON list of full paths or claimed IRIs").optional().class(XSD_STRING))
                    .input(
                        ArgSpec::new("origin")
                            .summary("mirror: the source of truth this copy tracks")
                            .optional()
                            .class(XSD_STRING),
                    )
                    .input(entries_spec())
                    .output(TEXT_PLAIN_UTF8),
            )
            .action(
                ActionSpec::new(Verb::Delete)
                    .summary(
                        "retire this namespace — a tombstone, never a release: the claim \
                         survives so the prefix can never be re-issued",
                    )
                    .requires(CAP_ADMIN_ANY)
                    .input(
                        ArgSpec::new("prefix")
                            .summary("the namespace to retire (piped content is the fallback)")
                            .class(XSD_STRING),
                    )
                    .input(content_spec())
                    .input(
                        ArgSpec::new("reason")
                            .summary("why, for whoever dereferences an IRI under it")
                            .optional()
                            .class(XSD_STRING),
                    )
                    .output(TEXT_PLAIN_UTF8),
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Registry;
    use crate::space;
    use futures::executor::block_on;
    use ikigai_core::{Capability, Endpoint, FnEndpoint, Kernel};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier, Mutex};

    /// A registry source that is both readable and writable, standing in for
    /// the operator's file. The module never learns which it is.
    #[derive(Clone, Default)]
    struct Store(Arc<Mutex<String>>);

    impl Store {
        fn new(json: &str) -> Store {
            Store(Arc::new(Mutex::new(json.to_string())))
        }
        fn read(&self) -> Registry {
            Registry::from_json(self.0.lock().unwrap().as_bytes()).expect("valid registry")
        }
        fn endpoint(&self) -> FnEndpoint {
            self.endpoint_with_barrier(None)
        }
        fn endpoint_with_barrier(&self, barrier: Option<Arc<Barrier>>) -> FnEndpoint {
            let cell = self.0.clone();
            let first_read = AtomicBool::new(true);
            FnEndpoint::new("registry-source", move |inv: &Invocation<'_>| {
                if inv.request.verb == Verb::Sink {
                    let body = inv.inline_arg("content")?;
                    let mut current = cell.lock().unwrap();
                    let token = Representation::new(
                        ReprType::new("application/json"),
                        current.as_bytes().to_vec(),
                    )
                    .content_id()
                    .to_string();
                    let expected = inv.inline_str("if-match")?;
                    if expected != token {
                        return Err(Error::Conflict(format!(
                            "name: {REGISTRY_IRI} changed; current token is {token}; read it again"
                        )));
                    }
                    *current = String::from_utf8_lossy(body).into_owned();
                    return Ok(Representation::new(text_plain_utf8(), b"stored".to_vec()));
                }
                let json = cell.lock().unwrap().clone();
                if let Some(barrier) = &barrier {
                    if first_read.swap(false, Ordering::SeqCst) {
                        barrier.wait();
                    }
                }
                Ok(Representation::new(
                    ReprType::new("application/json"),
                    json.into_bytes(),
                ))
            })
        }
    }

    const EMPTY: &str = r#"{"namespaces":[]}"#;
    const ONE: &str = r#"{"namespaces":[{"prefix":"resmud","owner":"urn:cap:name:admin:resmud",
        "strategy":"hosted","source":"urn:file:resmud-vocab"}]}"#;

    fn kernel(store: &Store) -> Kernel {
        Kernel::new(Arc::new(
            space().bind(ikigai_core::Exact::new(REGISTRY_IRI), store.endpoint()),
        ))
    }

    fn call(
        kernel: &Kernel,
        verb: Verb,
        target: &str,
        args: &[(&str, &str)],
        cap: &Capability,
    ) -> Result<String> {
        let mut request = Request::new(verb, Iri::parse(target).unwrap());
        for (name, value) in args {
            request = request.with_arg(*name, ArgRef::Inline(value.as_bytes().to_vec()));
        }
        let repr = block_on(kernel.issue(request, cap))?;
        Ok(String::from_utf8(repr.bytes.clone()).expect("utf-8"))
    }

    fn claimant() -> Capability {
        Capability::scoped([CAP_CLAIM])
    }

    /// Independent kernels model writers that cannot coordinate in process.
    /// Both Source calls snapshot the same bytes before either Sink can land.
    #[test]
    fn racing_registry_writers_refuse_the_stale_token() {
        let claim_a = [
            ("prefix", "alpha"),
            ("strategy", "redirect"),
            ("target", "https://alpha.example/"),
        ];
        let claim_b = [
            ("prefix", "beta"),
            ("strategy", "redirect"),
            ("target", "https://beta.example/"),
        ];
        let update = [
            ("prefix", "resmud"),
            ("strategy", "redirect"),
            ("target", "https://resmud.example/new"),
        ];
        let other_update = [
            ("prefix", "resmud"),
            ("strategy", "mirror"),
            ("origin", "https://resmud.example/mirror"),
        ];
        let retire = [("prefix", "resmud"), ("reason", "superseded")];
        for (left_verb, left_target, left_args, right_target, right_args) in [
            (
                Verb::Sink,
                "urn:name:claim",
                &claim_a[..],
                "urn:name:claim",
                &claim_b[..],
            ),
            (
                Verb::Sink,
                "urn:name:admin",
                &update[..],
                "urn:name:admin",
                &other_update[..],
            ),
            (
                Verb::Delete,
                "urn:name:admin",
                &retire[..],
                "urn:name:admin",
                &update[..],
            ),
            (
                Verb::Sink,
                "urn:name:claim",
                &claim_a[..],
                "urn:name:admin",
                &update[..],
            ),
        ] {
            let store = Store::new(ONE);
            let barrier = Arc::new(Barrier::new(2));
            let writer = || {
                Kernel::new(Arc::new(space().bind(
                    ikigai_core::Exact::new(REGISTRY_IRI),
                    store.endpoint_with_barrier(Some(barrier.clone())),
                )))
            };
            let left = writer();
            let right = writer();
            let (a, b) = std::thread::scope(|threads| {
                let a = threads.spawn(|| {
                    call(
                        &left,
                        left_verb,
                        left_target,
                        left_args,
                        &Capability::root(),
                    )
                });
                let b = threads.spawn(|| {
                    call(
                        &right,
                        Verb::Sink,
                        right_target,
                        right_args,
                        &Capability::root(),
                    )
                });
                (a.join().unwrap(), b.join().unwrap())
            });
            assert_eq!(
                usize::from(a.is_ok()) + usize::from(b.is_ok()),
                1,
                "exactly one writer must land: {a:?}, {b:?}"
            );
            let (err, winner_args, loser_args) = match (a, b) {
                (Err(err), Ok(_)) => (err, right_args, left_args),
                (Ok(_), Err(err)) => (err, left_args, right_args),
                _ => unreachable!("exactly one writer succeeded"),
            };
            let stored = store.0.lock().unwrap().clone();
            assert!(
                stored.contains(winner_args.last().unwrap().1),
                "the winning edit survives: {stored}"
            );
            assert!(
                !stored.contains(loser_args.last().unwrap().1),
                "the stale edit writes nothing: {stored}"
            );
            let current =
                Representation::new(ReprType::new("application/json"), stored.into_bytes())
                    .content_id()
                    .to_string();
            assert!(
                matches!(&err, Error::Conflict(message) if message.contains(&current)),
                "stale writer must get Conflict naming {current}: {err:?}"
            );
        }
    }

    // --- claiming ----------------------------------------------------------

    #[test]
    fn a_claim_records_the_namespace_and_defaults_the_owner() {
        let store = Store::new(EMPTY);
        let out = call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:claim",
            &[
                ("prefix", "resmud"),
                ("strategy", "hosted"),
                ("source", "urn:file:resmud-vocab"),
            ],
            &claimant(),
        )
        .expect("claims");
        assert!(out.contains("urn:cap:name:admin:resmud"), "got: {out}");

        let stored = store.read();
        assert_eq!(stored.namespaces.len(), 1);
        assert_eq!(stored.namespaces[0].owner, "urn:cap:name:admin:resmud");
    }

    #[test]
    fn a_claim_records_the_hosted_name_mode_and_documents() {
        let store = Store::new(EMPTY);
        call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:claim",
            &[
                ("prefix", "vocab/"),
                ("strategy", "hosted"),
                ("source", "urn:file:vocab"),
                ("names", "exact"),
                ("documents", r#"["vocab/core"]"#),
            ],
            &claimant(),
        )
        .unwrap();
        assert_eq!(
            store.read().namespaces[0].strategy,
            Strategy::Hosted {
                source: "urn:file:vocab".into(),
                names: crate::registry::Names::Exact,
                documents: vec!["vocab/core".into()],
            }
        );
    }

    /// The signup gate. Without it anyone reaching the endpoint could become a
    /// tenant, which is the whole of the multi-tenancy authority story.
    #[test]
    fn claiming_without_the_claim_capability_is_denied() {
        let store = Store::new(EMPTY);
        let err = call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:claim",
            &[
                ("prefix", "resmud"),
                ("strategy", "hosted"),
                ("source", "urn:file:resmud-vocab"),
            ],
            &Capability::scoped(["urn:cap:something:else"]),
        )
        .expect_err("no claim capability");
        assert!(matches!(err, Error::Denied(_)), "got: {err:?}");
        assert!(store.read().namespaces.is_empty(), "nothing was written");
    }

    #[test]
    fn a_conflicting_claim_is_refused_and_writes_nothing() {
        let store = Store::new(ONE);
        let err = call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:claim",
            &[
                ("prefix", "resmud/core"),
                ("strategy", "redirect"),
                ("target", "https://example.test/"),
            ],
            &claimant(),
        )
        .expect_err("overlaps");
        assert!(err.to_string().contains("resmud"), "names the claim: {err}");
        assert_eq!(store.read().namespaces.len(), 1, "registry unchanged");
    }

    #[test]
    fn a_strategy_missing_its_companion_argument_is_refused() {
        let store = Store::new(EMPTY);
        let err = call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:claim",
            &[("prefix", "acme"), ("strategy", "redirect")],
            &claimant(),
        )
        .expect_err("redirect needs a target");
        assert!(
            matches!(err, Error::MissingArgument(ref a) if a == "target"),
            "got: {err:?}"
        );
    }

    #[test]
    fn an_unknown_strategy_lists_the_real_ones() {
        let store = Store::new(EMPTY);
        let err = call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:claim",
            &[("prefix", "acme"), ("strategy", "teleport")],
            &claimant(),
        )
        .expect_err("no such strategy");
        assert!(
            err.to_string().contains("hosted"),
            "offers the choices: {err}"
        );
    }

    // --- administering -----------------------------------------------------

    fn owner_of(prefix: &str) -> Capability {
        Capability::scoped([admin_scope(prefix)])
    }

    #[test]
    fn the_owner_can_change_how_a_namespace_resolves() {
        let store = Store::new(ONE);
        call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:admin",
            &[
                ("prefix", "resmud"),
                ("strategy", "redirect"),
                ("target", "https://resmud.example/ns"),
            ],
            &owner_of("resmud"),
        )
        .expect("updates");
        assert_eq!(
            store.read().namespaces[0].strategy,
            Strategy::Redirect {
                table: None,
                names: Default::default(),
                target: "https://resmud.example/ns".into(),
                status: RedirectStatus::default(),
                rules: Vec::new(),
            }
        );
    }

    /// What a file can say, an administrator can say, held to the same rule; and
    /// a refused edit stores nothing.
    #[test]
    fn a_redirects_status_and_rules_are_set_and_checked_like_a_files() {
        let store = Store::new(ONE);
        let kernel = kernel(&store);
        let update = |extra: &[(&'static str, &'static str)]| {
            let mut args = vec![
                ("prefix", "resmud"),
                ("strategy", "redirect"),
                ("target", "https://resmud.example/ns"),
            ];
            args.extend_from_slice(extra);
            call(
                &kernel,
                Verb::Sink,
                "urn:name:admin",
                &args,
                &owner_of("resmud"),
            )
        };
        let before = store.read();
        for (extra, name) in [
            (("status", "404"), "status"),
            (("status", "soon"), "status"),
            (("rules", "not json"), "rules"),
            (
                ("rules", r#"[{"match":"{x}","target":"https://{x}/"}]"#),
                "rules",
            ),
        ] {
            let err = update(&[extra]).expect_err(extra.1);
            assert!(is_invalid(&err, name), "{extra:?} got: {err:?}");
            assert_eq!(store.read(), before, "{extra:?} must store nothing");
        }

        update(&[
            ("status", "308"),
            (
                "rules",
                r#"[{"match":"a/{x}","target":"https://resmud.example/{x}","status":301}]"#,
            ),
        ])
        .expect("updates");
        assert_eq!(
            store.read().namespaces[0].strategy,
            Strategy::Redirect {
                table: None,
                names: Default::default(),
                target: "https://resmud.example/ns".into(),
                status: RedirectStatus::new(308).unwrap(),
                rules: vec![Rule {
                    pattern: "a/{x}".into(),
                    target: "https://resmud.example/{x}".into(),
                    status: RedirectStatus::new(301),
                }],
            }
        );
    }

    /// The check that makes tenancy real: holding SOME admin capability must
    /// not confer authority over SOMEONE ELSE'S namespace. The kernel's
    /// wildcard floor passes here — only the exact per-prefix check refuses.
    #[test]
    fn another_tenants_admin_capability_does_not_reach_this_namespace() {
        let store = Store::new(ONE);
        let err = call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:admin",
            &[
                ("prefix", "resmud"),
                ("strategy", "redirect"),
                ("target", "https://attacker.example/"),
            ],
            &owner_of("acme"),
        )
        .expect_err("not their namespace");
        assert!(matches!(err, Error::Denied(_)), "got: {err:?}");
        assert!(
            err.to_string().contains("urn:cap:name:admin:resmud"),
            "names the capability needed: {err}"
        );
        assert_eq!(
            store.read().namespaces[0].strategy,
            Strategy::Hosted {
                source: "urn:file:resmud-vocab".into(),
                names: Default::default(),
                documents: Vec::new(),
            },
            "the registry must be untouched"
        );
    }

    /// Claiming is not administering: the signup capability confers no
    /// authority over namespaces already claimed.
    #[test]
    fn the_claim_capability_does_not_confer_administration() {
        let store = Store::new(ONE);
        let err = call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:admin",
            &[
                ("prefix", "resmud"),
                ("strategy", "mirror"),
                ("origin", "https://elsewhere.example/"),
            ],
            &claimant(),
        )
        .expect_err("claim is not admin");
        assert!(matches!(err, Error::Denied(_)), "got: {err:?}");
    }

    // --- retirement --------------------------------------------------------

    #[test]
    fn delete_retires_a_namespace_rather_than_removing_it() {
        let store = Store::new(ONE);
        let out = call(
            &kernel(&store),
            Verb::Delete,
            "urn:name:admin",
            &[("prefix", "resmud"), ("reason", "project ended")],
            &owner_of("resmud"),
        )
        .expect("retires");
        assert!(out.contains("project ended"), "got: {out}");

        let stored = store.read();
        assert_eq!(stored.namespaces.len(), 1, "the claim must survive");
        assert_eq!(
            stored.namespaces[0].strategy,
            Strategy::Retired {
                reason: "project ended".into()
            }
        );
    }

    /// The permanence guarantee, end to end: once retired, the prefix can never
    /// be handed to anyone else — so no later owner can answer for IRIs an
    /// earlier owner minted.
    #[test]
    fn a_retired_prefix_cannot_be_reclaimed() {
        let store = Store::new(ONE);
        let kernel = kernel(&store);
        call(
            &kernel,
            Verb::Delete,
            "urn:name:admin",
            &[("prefix", "resmud")],
            &owner_of("resmud"),
        )
        .expect("retires");

        let err = call(
            &kernel,
            Verb::Sink,
            "urn:name:claim",
            &[
                ("prefix", "resmud"),
                ("strategy", "redirect"),
                ("target", "https://someone-else.example/"),
            ],
            &claimant(),
        )
        .expect_err("still claimed");
        assert!(matches!(err, Error::Denied(_)), "got: {err:?}");
    }

    #[test]
    fn a_retired_namespace_resolves_as_a_permanent_absence_that_explains_itself() {
        let store = Store::new(ONE);
        let kernel = kernel(&store);
        call(
            &kernel,
            Verb::Delete,
            "urn:name:admin",
            &[("prefix", "resmud"), ("reason", "superseded")],
            &owner_of("resmud"),
        )
        .expect("retires");

        let err = call(
            &kernel,
            Verb::Source,
            "urn:name:resolve",
            &[("path", "resmud/core")],
            &Capability::root(),
        )
        .expect_err("retired");
        assert!(matches!(err, Error::Gone(_)), "got: {err:?}");
        assert!(
            err.to_string().contains("superseded"),
            "explains why: {err}"
        );
    }

    /// Retirement must not be reachable by mistyping an ordinary update.
    #[test]
    fn retirement_cannot_be_set_as_a_strategy() {
        let store = Store::new(ONE);
        let err = call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:admin",
            &[("prefix", "resmud"), ("strategy", "retired")],
            &owner_of("resmud"),
        )
        .expect_err("not this way");
        assert!(
            err.to_string().contains("Delete"),
            "points at the verb: {err}"
        );
    }

    #[test]
    fn administering_an_unclaimed_namespace_is_not_found() {
        let store = Store::new(EMPTY);
        let err = call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:admin",
            &[
                ("prefix", "ghost"),
                ("strategy", "hosted"),
                ("source", "urn:file:x"),
            ],
            &owner_of("ghost"),
        )
        .expect_err("nothing to administer");
        assert!(matches!(err, Error::NotFound(_)), "got: {err:?}");
    }

    // --- the reserved deny position (ledger #874) ---------------------------

    fn is_invalid(err: &Error, arg: &str) -> bool {
        matches!(err, Error::InvalidArgument { name, .. } if name == arg)
    }

    /// The defect this refusal exists for, pinned against core: the scope a
    /// `-acme` claim would hand its owner is an exclusion, and core never grants
    /// one even to its holder. If core ever stops treating it so, the refusal
    /// below is guarding nothing and this test says so first.
    #[test]
    fn a_dash_prefix_would_get_an_admin_scope_core_never_grants() {
        let scope = admin_scope("-acme");
        assert!(is_deny_scope(&scope), "{scope} is in the reserved position");
        assert!(
            !owner_of("-acme").allows(&scope),
            "held, and still not granted"
        );
        assert!(!is_deny_scope(&admin_scope("acme-corp")));
        assert!(!is_deny_scope(&admin_scope("acme/-draft")));
        assert!(!is_deny_scope(&admin_scope("/-acme")));
    }

    /// Without the refusal this claim SUCCEEDED (reproduced on core 0.1.86) and
    /// recorded an owner that could never administer it: a later admin call as
    /// that owner came back `Denied` naming the very token the caller held.
    #[test]
    fn a_prefix_beginning_with_a_dash_cannot_be_claimed() {
        let store = Store::new(EMPTY);
        let kernel = kernel(&store);
        let err = call(
            &kernel,
            Verb::Sink,
            "urn:name:claim",
            &[
                ("prefix", "-acme"),
                ("strategy", "redirect"),
                ("target", "https://acme.example/ns"),
            ],
            &claimant(),
        )
        .expect_err("reserved position");
        assert!(is_invalid(&err, "prefix"), "got: {err:?}");
        let text = err.to_string();
        assert!(text.contains("cannot begin with `-`"), "says why: {text}");
        assert!(
            text.contains("urn:cap:name:admin:-acme"),
            "names the scope: {text}"
        );

        // The piped form reaches the same check.
        let err = call(
            &kernel,
            Verb::Sink,
            "urn:name:claim",
            &[
                ("content", "-acme\n"),
                ("strategy", "redirect"),
                ("target", "https://acme.example/ns"),
            ],
            &claimant(),
        )
        .expect_err("piped, still reserved");
        assert!(is_invalid(&err, "prefix"), "got: {err:?}");
        assert!(store.read().namespaces.is_empty(), "nothing was written");
    }

    /// Only the reserved position is refused: a `-` anywhere else is an ordinary
    /// character and the namespace is administrable by its owner.
    #[test]
    fn a_dash_past_the_reserved_position_is_an_ordinary_prefix() {
        for prefix in ["acme-corp", "acme/-draft"] {
            let store = Store::new(EMPTY);
            let kernel = kernel(&store);
            call(
                &kernel,
                Verb::Sink,
                "urn:name:claim",
                &[
                    ("prefix", prefix),
                    ("strategy", "redirect"),
                    ("target", "https://acme.example/ns"),
                ],
                &claimant(),
            )
            .unwrap_or_else(|e| panic!("{prefix} claims: {e}"));
            call(
                &kernel,
                Verb::Sink,
                "urn:name:admin",
                &[
                    ("prefix", prefix),
                    ("strategy", "redirect"),
                    ("target", "https://acme.example/v2"),
                ],
                &owner_of(prefix),
            )
            .unwrap_or_else(|e| panic!("{prefix} is administrable: {e}"));
        }
    }

    /// Administering a `-` prefix says why it cannot work, BEFORE the capability
    /// check and before the registry is read, rather than a `Denied` naming the
    /// token the caller holds. A file can no longer hold one, but this one has not
    /// been loaded yet, and the refusal must be the same whichever comes first.
    #[test]
    fn administering_a_dash_prefix_is_refused_before_the_capability_check() {
        const HELD: &str = r#"{"namespaces":[{"prefix":"-acme","owner":"urn:cap:name:admin:-acme",
                "strategy":"redirect","target":"https://acme.example/ns"}]}"#;
        let store = Store::new(HELD);
        let kernel = kernel(&store);
        for (verb, args) in [
            (
                Verb::Sink,
                vec![
                    ("prefix", "-acme"),
                    ("strategy", "redirect"),
                    ("target", "https://x.example/"),
                ],
            ),
            (Verb::Delete, vec![("prefix", "-acme")]),
        ] {
            let err = call(&kernel, verb, "urn:name:admin", &args, &owner_of("-acme"))
                .expect_err("reserved position");
            assert!(is_invalid(&err, "prefix"), "{verb:?} got: {err:?}");
            assert!(err.to_string().contains("cannot begin with `-`"));
        }
        assert_eq!(
            *store.0.lock().unwrap(),
            HELD,
            "the registry must be untouched"
        );
    }

    /// The other caller-chosen value that can land in a reserved position: an
    /// explicit `owner`. A deny-shaped one can never be held as authority.
    #[test]
    fn a_deny_shaped_owner_is_refused() {
        for owner in ["urn:cap:name:admin:-acme", "urn:cap:net:-acme.example"] {
            let store = Store::new(EMPTY);
            let err = call(
                &kernel(&store),
                Verb::Sink,
                "urn:name:claim",
                &[
                    ("prefix", "acme"),
                    ("strategy", "redirect"),
                    ("target", "https://acme.example/ns"),
                    ("owner", owner),
                ],
                &claimant(),
            )
            .expect_err("an exclusion owns nothing");
            assert!(is_invalid(&err, "owner"), "got: {err:?}");
            assert!(err.to_string().contains("exclusion"), "says why: {err}");
            assert!(store.read().namespaces.is_empty(), "nothing was written");
        }
    }

    // --- the owner is the authority (ledger #883) ----------------------------

    const STAFF: &str = "urn:cap:name:admin:staff";

    fn update_as(store: &Store, prefix: &str, capability: &Capability) -> Result<String> {
        call(
            &kernel(store),
            Verb::Sink,
            "urn:name:admin",
            &[
                ("prefix", prefix),
                ("strategy", "redirect"),
                ("target", "https://acme.example/v2"),
            ],
            capability,
        )
    }

    /// `owner=` was recorded and then ignored: the capability it named was refused,
    /// and the one it replaced still administered the namespace.
    #[test]
    fn a_named_owner_administers_the_namespace_and_nothing_else_does() {
        let store = Store::new(EMPTY);
        let out = call(
            &kernel(&store),
            Verb::Sink,
            "urn:name:claim",
            &[
                ("prefix", "acme"),
                ("strategy", "redirect"),
                ("target", "https://acme.example/ns"),
                ("owner", STAFF),
            ],
            &claimant(),
        )
        .expect("an operator provisions it for someone else");
        assert_eq!(out, format!("claimed acme\t{STAFF}\n"));

        let err = update_as(&store, "acme", &owner_of("acme")).expect_err("not its owner");
        assert!(matches!(err, Error::Denied(_)), "got: {err:?}");
        assert!(err.to_string().contains(STAFF), "names its owner: {err}");

        update_as(&store, "acme", &Capability::scoped([STAFF])).expect("its owner administers it");
        call(
            &kernel(&store),
            Verb::Delete,
            "urn:name:admin",
            &[("prefix", "acme")],
            &Capability::scoped([STAFF]),
        )
        .expect("its owner retires it");
    }

    /// An owner written in the file counts as one named at a claim does: an IRI prefix
    /// is usually owned by a scope that does not spell the IRI.
    #[test]
    fn an_owner_from_the_file_administers_an_iri_prefix() {
        let store = Store::new(
            r#"{"namespaces":[{"prefix":"urn:urnid:acme:","owner":"urn:cap:name:admin:acme",
                "strategy":"redirect","target":"https://acme.example/ns"}]}"#,
        );
        update_as(&store, "urn:urnid:acme:", &owner_of("acme")).expect("its owner administers it");
    }

    /// A namespace that is not public is absent to a capability not holding its owner,
    /// here too: administering one answers in exactly the words a name nobody claims
    /// does, whichever capability asks.
    #[test]
    fn a_private_namespace_cannot_be_found_by_administering_it() {
        let store = Store::new(&format!(
            r#"{{"namespaces":[{{"prefix":"hidden","owner":"{STAFF}","public":false,
                "strategy":"redirect","target":"https://acme.example/ns"}}]}}"#
        ));
        let empty = Store::new(EMPTY);
        for capability in [owner_of("hidden"), owner_of("other")] {
            let held = update_as(&store, "hidden", &capability).expect_err("not its owner");
            let absent = update_as(&empty, "hidden", &capability).expect_err("nobody claims it");
            assert_eq!(held.to_string(), absent.to_string());
            assert_eq!(
                std::mem::discriminant(&held),
                std::mem::discriminant(&absent)
            );
        }
        update_as(&store, "hidden", &Capability::scoped([STAFF])).expect("its owner sees it");
    }

    /// The kernel admits only a capability holding a grant under the administrative
    /// family, so an owner elsewhere, or none, would be recorded and never usable.
    #[test]
    fn an_owner_that_could_not_administer_is_refused() {
        for owner in [
            "urn:cap:org:staff",
            "someone",
            "",
            "   ",
            "urn:cap:name:admin:",
        ] {
            let store = Store::new(EMPTY);
            let err = call(
                &kernel(&store),
                Verb::Sink,
                "urn:name:claim",
                &[
                    ("prefix", "acme"),
                    ("strategy", "redirect"),
                    ("target", "https://acme.example/ns"),
                    ("owner", owner),
                ],
                &claimant(),
            )
            .expect_err("it could never administer this");
            assert!(is_invalid(&err, "owner"), "{owner:?} got: {err:?}");
            assert!(store.read().namespaces.is_empty(), "nothing was written");
        }
    }

    // --- the declared contract ---------------------------------------------

    /// Declared = enforced. If an action stops declaring its capability the
    /// manifold over-offers, which is the failure the field guide names.
    #[test]
    fn the_actions_declare_the_capabilities_they_enforce() {
        let claim_desc = format!("{:?}", claim().describe());
        assert!(
            claim_desc.contains(CAP_CLAIM),
            "claim declares it: {claim_desc}"
        );

        let admin_desc = format!("{:?}", admin().describe());
        assert!(admin_desc.contains(CAP_ADMIN_ANY), "admin declares it");
        assert!(admin_desc.contains("Delete"), "admin declares Delete");
        assert!(admin_desc.contains("Sink"), "admin declares Sink");
    }
}
