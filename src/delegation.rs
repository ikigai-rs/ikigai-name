//! A delegation the namespace holder signs, and re-points, with a recovery key they hold.
//!
//! A log of [`Delegation`] records says which resolver answers for a namespace. Each record
//! is signed by the key the record before it named. The first is signed by the key pinned
//! for the namespace. Checking a log needs only the pin and the log: no registry, kernel,
//! store or network. So a holder can move their names to another resolver with this
//! service stopped. The design, and what is not built yet, is in
//! `docs/design/holder-delegation.md`.
//!
//! ```
//! use ikigai_name::delegation::{verify, Delegation, RecoveryKey};
//!
//! // The holder's key. Only its public half is ever shared.
//! let secret = [7u8; 32];
//! let pin = RecoveryKey::from_secret(&secret);
//!
//! let first = Delegation::signed(&secret, "resmud", None, "https://old.example/", &pin);
//! let moved = Delegation::signed(&secret, "resmud", Some(&first), "https://new.example/", &pin);
//!
//! let head = verify(&pin, "resmud", &[first, moved]).unwrap();
//! assert_eq!(head.resolver, "https://new.example/");
//! assert_eq!(head.seq, 1);
//! ```

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;

/// The first line of every signing input, naming the format and its version.
pub const FORMAT: &str = "ikigai-name-delegation/1";

const KEY_PREFIX: &str = "ed25519:";
const DIGEST_PREFIX: &str = "sha256:";

/// The public half of a recovery key, written `ed25519:` followed by 64 lowercase hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryKey(VerifyingKey);

impl RecoveryKey {
    /// Read `ed25519:<64 hex digits>`, or say why not.
    pub fn parse(text: &str) -> Result<Self, String> {
        let Some(hex) = text.strip_prefix(KEY_PREFIX) else {
            return Err(format!(
                "\"{text}\" is not a recovery key: it must begin `{KEY_PREFIX}`"
            ));
        };
        let bytes: [u8; 32] = from_hex(hex)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| {
                format!(
                    "\"{text}\" is not a recovery key: after `{KEY_PREFIX}` it must have 64 hex digits"
                )
            })?;
        VerifyingKey::from_bytes(&bytes)
            .map(RecoveryKey)
            .map_err(|_| format!("\"{text}\" is not a recovery key: it is not a point on Ed25519"))
    }

    /// The public half of the key whose 32-byte secret is `secret`.
    pub fn from_secret(secret: &[u8; 32]) -> Self {
        RecoveryKey(SigningKey::from_bytes(secret).verifying_key())
    }
}

impl fmt::Display for RecoveryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{KEY_PREFIX}{}", to_hex(self.0.as_bytes()))
    }
}

/// One signed record in a namespace's delegation log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delegation {
    /// The claimed prefix, as the registry claims it.
    pub namespace: String,
    /// 0 for the first record, then one more than the record before.
    pub seq: u64,
    /// The [`digest`](Delegation::digest) of the record before. Absent at `seq` 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev: Option<String>,
    /// The `https://` resolver that answers for the namespace from this record on.
    pub resolver: String,
    /// The key that may sign the next record, as `ed25519:<hex>`.
    pub recovery: String,
    /// The Ed25519 signature over [`signing_input`](Delegation::signing_input), in hex.
    pub sig: String,
}

impl Delegation {
    /// The exact bytes the signature covers: fixed lines in a fixed order, not JSON, so
    /// two implementations sign the same bytes with no canonicalization to agree on.
    pub fn signing_input(&self) -> Vec<u8> {
        let mut text = format!(
            "{FORMAT}\nnamespace: {}\nseq: {}\n",
            self.namespace, self.seq
        );
        if let Some(prev) = &self.prev {
            text.push_str(&format!("prev: {prev}\n"));
        }
        text.push_str(&format!(
            "resolver: {}\nrecovery: {}\n",
            self.resolver, self.recovery
        ));
        text.into_bytes()
    }

    /// `sha256:` and the hex of SHA-256 over the signing input and the signature, so a
    /// `prev` pins the exact signed record.
    pub fn digest(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(self.signing_input());
        hash.update(format!("sig: {}\n", self.sig).as_bytes());
        format!("{DIGEST_PREFIX}{}", to_hex(&hash.finalize()))
    }

    /// A record following `prev` (or the first, given `None`), signed with the 32-byte
    /// secret `secret`. This is the holder's side; a resolver only verifies.
    pub fn signed(
        secret: &[u8; 32],
        namespace: &str,
        prev: Option<&Delegation>,
        resolver: &str,
        next: &RecoveryKey,
    ) -> Self {
        let mut record = Delegation {
            namespace: namespace.to_owned(),
            seq: prev.map_or(0, |p| p.seq + 1),
            prev: prev.map(Delegation::digest),
            resolver: resolver.to_owned(),
            recovery: next.to_string(),
            sig: String::new(),
        };
        let signature = SigningKey::from_bytes(secret).sign(&record.signing_input());
        record.sig = to_hex(&signature.to_bytes());
        record
    }
}

/// The last record of a log that verified: where the namespace resolves now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    /// The namespace the log is for.
    pub namespace: String,
    /// The head record's `seq`.
    pub seq: u64,
    /// The head record's [`digest`](Delegation::digest). An answer derived from this
    /// head carries it, so a cache can tell a re-point.
    pub digest: String,
    /// The resolver that answers for the namespace.
    pub resolver: String,
    /// The key that may sign the next record.
    pub recovery: RecoveryKey,
}

/// A [`Head`] as the registry stores it on a namespace: plain strings, checked at load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredHead {
    /// The head record's `seq`.
    pub seq: u64,
    /// The head record's digest (`sha256:` and 64 hex digits).
    pub digest: String,
    /// The `https://` resolver that answers for the namespace.
    pub resolver: String,
    /// The key that may sign the next record (`ed25519:` and 64 hex digits).
    pub recovery: String,
}

impl StoredHead {
    /// The stored form of a verified head.
    pub fn of(head: &Head) -> Self {
        StoredHead {
            seq: head.seq,
            digest: head.digest.clone(),
            resolver: head.resolver.clone(),
            recovery: head.recovery.to_string(),
        }
    }

    /// Whether the registry may hold this: a malformed head would be trusted as verified.
    pub fn check(&self) -> Result<(), String> {
        let digest_ok = self.digest.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !digest_ok {
            return Err(format!(
                "its stored head's digest {:?} is not sha256: and 64 hex digits",
                self.digest
            ));
        }
        if !is_https_url(&self.resolver) {
            return Err(format!(
                "its stored head's resolver {:?} is not an https:// address with a host",
                self.resolver
            ));
        }
        RecoveryKey::parse(&self.recovery)
            .map_err(|e| format!("its stored head's recovery key: {e}"))?;
        Ok(())
    }

    /// The head, for [`repoint`]. `namespace` is the claimed prefix.
    pub fn to_head(&self, namespace: &str) -> Result<Head, String> {
        self.check()?;
        Ok(Head {
            namespace: namespace.to_owned(),
            seq: self.seq,
            digest: self.digest.clone(),
            resolver: self.resolver.clone(),
            recovery: RecoveryKey::parse(&self.recovery)?,
        })
    }
}

/// Why a log, or one record in it, is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegationError {
    /// The log has no records.
    Empty {
        /// The namespace the log was offered for.
        namespace: String,
    },
    /// One record is wrong; the whole log is refused.
    Record {
        /// The namespace the log was offered for.
        namespace: String,
        /// The record's place in the log, which is the `seq` it should have.
        seq: u64,
        /// What is wrong with it.
        reason: String,
    },
    /// The log is valid but shorter than the head already held, so it would move the
    /// namespace back.
    Rollback {
        /// The namespace.
        namespace: String,
        /// The `seq` of the head already held.
        held: u64,
        /// The `seq` of the log's head.
        offered: u64,
    },
    /// The log is valid but holds a different record at the held head's `seq`.
    Fork {
        /// The namespace.
        namespace: String,
        /// The held head's `seq`: the record the log holds differently. The resolver keeps only
        /// the head, not earlier records, so it cannot say whether the logs diverged sooner.
        seq: u64,
    },
}

impl fmt::Display for DelegationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DelegationError::Empty { namespace } => write!(
                f,
                "name: the delegation log for \"{namespace}\" has no records; it must start with the record at seq 0"
            ),
            DelegationError::Record {
                namespace,
                seq,
                reason,
            } => write!(
                f,
                "name: the delegation log for \"{namespace}\" is refused: record {seq} {reason}"
            ),
            DelegationError::Rollback {
                namespace,
                held,
                offered,
            } => write!(
                f,
                "name: the delegation log for \"{namespace}\" ends at record {offered}, before record {held} already held here, so it would move the namespace back; send the whole log"
            ),
            DelegationError::Fork { namespace, seq } => write!(
                f,
                "name: the delegation log for \"{namespace}\" has a different record {seq} from the one already held here, so it is not a continuation of it; the namespace stays where it is"
            ),
        }
    }
}

impl std::error::Error for DelegationError {}

/// Check `log` for `namespace` against the pinned key, and return its head.
///
/// Every record must name `namespace`, have its place in the log as its `seq`, link to the
/// record before by digest, name an `https://` resolver and a parseable next key, and be
/// signed (under Ed25519's strict rules) by the pinned key at `seq` 0 or the previous
/// record's `recovery` after it. One bad record refuses the whole log.
pub fn verify(
    pin: &RecoveryKey,
    namespace: &str,
    log: &[Delegation],
) -> Result<Head, DelegationError> {
    let mut signer = *pin;
    let mut prev_digest: Option<String> = None;
    let mut head = None;
    for (place, record) in log.iter().enumerate() {
        let seq = place as u64;
        let refuse = |reason: String| DelegationError::Record {
            namespace: namespace.to_owned(),
            seq,
            reason,
        };
        if let Some(field) = [
            &record.namespace,
            &record.resolver,
            &record.recovery,
            &record.sig,
        ]
        .into_iter()
        .chain(record.prev.as_ref())
        .find(|v| v.chars().any(char::is_control))
        {
            return Err(refuse(format!(
                "has a control character in \"{}\"; no field may hold one",
                field.escape_debug()
            )));
        }
        if record.namespace != namespace {
            return Err(refuse(format!(
                "is for the namespace \"{}\"",
                record.namespace
            )));
        }
        if record.seq != seq {
            return Err(refuse(format!(
                "says it is record {}; records must be numbered from 0 in order",
                record.seq
            )));
        }
        if record.prev != prev_digest {
            return Err(refuse(match &prev_digest {
                None => "has a prev, and the first record must not".to_owned(),
                Some(expected) => format!(
                    "does not follow record {}: its prev must be {expected}",
                    seq - 1
                ),
            }));
        }
        if !is_https_url(&record.resolver) {
            return Err(refuse(format!(
                "names the resolver \"{}\", which is not an https:// URL with a host",
                record.resolver
            )));
        }
        let next =
            RecoveryKey::parse(&record.recovery).map_err(|e| refuse(format!("names {e}")))?;
        let signature = from_hex(&record.sig)
            .and_then(|b| <[u8; 64]>::try_from(b).ok())
            .map(|b| Signature::from_bytes(&b))
            .ok_or_else(|| refuse("has a sig that is not 128 hex digits".to_owned()))?;
        if signer
            .0
            .verify_strict(&record.signing_input(), &signature)
            .is_err()
        {
            return Err(refuse(format!(
                "is not signed by {}, the key {}",
                signer,
                if seq == 0 {
                    "pinned for this namespace".to_owned()
                } else {
                    format!("record {} names", seq - 1)
                }
            )));
        }
        let digest = record.digest();
        head = Some(Head {
            namespace: namespace.to_owned(),
            seq,
            digest: digest.clone(),
            resolver: record.resolver.clone(),
            recovery: next,
        });
        signer = next;
        prev_digest = Some(digest);
    }
    head.ok_or_else(|| DelegationError::Empty {
        namespace: namespace.to_owned(),
    })
}

/// What [`repoint`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repoint {
    /// The log ends at the head already held.
    Unchanged(Head),
    /// The log continues the head already held (or none was held): this is the new head.
    Moved(Head),
}

/// Decide whether `log` replaces `held`, the head a resolver already has, if any.
///
/// The log must [`verify`]. A log that continues the held head (the same digest at the
/// held `seq`) and goes further moves the namespace. A shorter log is a rollback and a
/// different record at the held `seq` is a fork; both are refused, and the held head stays.
pub fn repoint(
    held: Option<&Head>,
    pin: &RecoveryKey,
    namespace: &str,
    log: &[Delegation],
) -> Result<Repoint, DelegationError> {
    let head = verify(pin, namespace, log)?;
    let Some(held) = held else {
        return Ok(Repoint::Moved(head));
    };
    if head.seq < held.seq {
        return Err(DelegationError::Rollback {
            namespace: namespace.to_owned(),
            held: held.seq,
            offered: head.seq,
        });
    }
    // verify() checked every record, so log[held.seq] exists when head.seq >= held.seq.
    if log[held.seq as usize].digest() != held.digest {
        return Err(DelegationError::Fork {
            namespace: namespace.to_owned(),
            seq: held.seq,
        });
    }
    Ok(if head.seq == held.seq {
        Repoint::Unchanged(head)
    } else {
        Repoint::Moved(head)
    })
}

fn is_https_url(text: &str) -> bool {
    text.strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .is_some_and(|host| !host.is_empty() && !host.contains(char::is_whitespace))
        && !text.contains(char::is_whitespace)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2)
        || !text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLDER: [u8; 32] = [1; 32];
    const ROTATED: [u8; 32] = [2; 32];
    const THIEF: [u8; 32] = [3; 32];

    fn key(secret: &[u8; 32]) -> RecoveryKey {
        RecoveryKey::from_secret(secret)
    }

    /// The holder's log, built and checked with nothing but the key: no registry, no
    /// kernel, no network. This is the re-point that works with the service stopped.
    fn log() -> Vec<Delegation> {
        let pin = key(&HOLDER);
        let first = Delegation::signed(&HOLDER, "resmud", None, "https://ours.example/", &pin);
        let moved = Delegation::signed(
            &HOLDER,
            "resmud",
            Some(&first),
            "https://holder.example/names/",
            &key(&ROTATED),
        );
        let again = Delegation::signed(
            &ROTATED,
            "resmud",
            Some(&moved),
            "https://elsewhere.example/",
            &key(&ROTATED),
        );
        vec![first, moved, again]
    }

    fn reason(err: DelegationError) -> String {
        err.to_string()
    }

    #[test]
    fn a_holder_repoints_and_rotates_with_only_their_key() {
        let log = log();
        let at_one = verify(&key(&HOLDER), "resmud", &log[..2]).unwrap();
        assert_eq!(at_one.resolver, "https://holder.example/names/");
        assert_eq!(at_one.recovery, key(&ROTATED));
        let head = verify(&key(&HOLDER), "resmud", &log).unwrap();
        assert_eq!(head.seq, 2);
        assert_eq!(head.resolver, "https://elsewhere.example/");
        assert_eq!(head.digest, log[2].digest());
    }

    #[test]
    fn the_log_survives_json() {
        let log = log();
        let json = serde_json::to_string(&log).unwrap();
        let back: Vec<Delegation> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, log);
        assert!(verify(&key(&HOLDER), "resmud", &back).is_ok());
        assert!(!json.contains("\"prev\":null"));
    }

    #[test]
    fn a_record_signed_by_anyone_else_is_refused() {
        let pin = key(&HOLDER);
        let forged = Delegation::signed(
            &THIEF,
            "resmud",
            None,
            "https://thief.example/",
            &key(&THIEF),
        );
        let err = reason(verify(&pin, "resmud", &[forged]).unwrap_err());
        assert!(err.contains("record 0 is not signed by"), "{err}");
        assert!(err.contains("pinned for this namespace"), "{err}");

        // After a rotation, the old key no longer signs.
        let mut log = log();
        log.truncate(2);
        let stale = Delegation::signed(
            &HOLDER,
            "resmud",
            Some(&log[1]),
            "https://x.example/",
            &key(&HOLDER),
        );
        log.push(stale);
        let err = reason(verify(&pin, "resmud", &log).unwrap_err());
        assert!(err.contains("record 2 is not signed by"), "{err}");
        assert!(err.contains("the key record 1 names"), "{err}");
    }

    #[test]
    fn an_edited_record_no_longer_verifies() {
        let mut log = log();
        log[1].resolver = "https://thief.example/".into();
        let err = reason(verify(&key(&HOLDER), "resmud", &log).unwrap_err());
        assert!(err.contains("record 1 is not signed"), "{err}");
    }

    #[test]
    fn records_must_chain_and_be_numbered() {
        let log = log();
        let err =
            reason(verify(&key(&HOLDER), "resmud", &[log[0].clone(), log[2].clone()]).unwrap_err());
        assert!(err.contains("record 1 says it is record 2"), "{err}");

        let mut relinked = log.clone();
        relinked[1].prev = Some(format!("{DIGEST_PREFIX}{}", "0".repeat(64)));
        let err = reason(verify(&key(&HOLDER), "resmud", &relinked).unwrap_err());
        assert!(err.contains("record 1 does not follow record 0"), "{err}");

        let err = reason(verify(&key(&HOLDER), "other", &log).unwrap_err());
        assert!(
            err.contains("record 0 is for the namespace \"resmud\""),
            "{err}"
        );

        let err = reason(verify(&key(&HOLDER), "resmud", &[]).unwrap_err());
        assert!(err.contains("has no records"), "{err}");
    }

    #[test]
    fn fields_that_could_change_the_signing_input_are_refused() {
        let pin = key(&HOLDER);
        let sneaky = Delegation::signed(
            &HOLDER,
            "resmud",
            None,
            "https://ours.example/\nresolver: https://thief.example/",
            &pin,
        );
        let err = reason(verify(&pin, "resmud", &[sneaky]).unwrap_err());
        assert!(err.contains("control character"), "{err}");

        for bad in [
            "http://plain.example/",
            "https://",
            "https:///path",
            "ftp://x/",
        ] {
            let record = Delegation::signed(&HOLDER, "resmud", None, bad, &pin);
            let err = reason(verify(&pin, "resmud", &[record]).unwrap_err());
            assert!(err.contains("not an https:// URL"), "{bad}: {err}");
        }
    }

    #[test]
    fn repoint_moves_forward_only() {
        let pin = key(&HOLDER);
        let log = log();
        let held = verify(&pin, "resmud", &log[..2]).unwrap();

        assert_eq!(
            repoint(None, &pin, "resmud", &log[..1]).unwrap(),
            Repoint::Moved(verify(&pin, "resmud", &log[..1]).unwrap())
        );
        assert_eq!(
            repoint(Some(&held), &pin, "resmud", &log[..2]).unwrap(),
            Repoint::Unchanged(held.clone())
        );
        let Repoint::Moved(head) = repoint(Some(&held), &pin, "resmud", &log).unwrap() else {
            panic!("a longer log that continues the held head moves the namespace");
        };
        assert_eq!(head.resolver, "https://elsewhere.example/");

        let err = repoint(Some(&head), &pin, "resmud", &log[..2]).unwrap_err();
        assert!(matches!(
            err,
            DelegationError::Rollback {
                held: 2,
                offered: 1,
                ..
            }
        ));
        assert!(reason(err).contains("would move the namespace back"));
    }

    #[test]
    fn a_fork_is_refused_and_the_held_head_stays() {
        let pin = key(&HOLDER);
        let log = log();
        let held = verify(&pin, "resmud", &log).unwrap();
        // The holder's own key signs a different record 1, and a record 2 after it.
        let other = Delegation::signed(
            &HOLDER,
            "resmud",
            Some(&log[0]),
            "https://fork.example/",
            &key(&ROTATED),
        );
        let after = Delegation::signed(
            &ROTATED,
            "resmud",
            Some(&other),
            "https://fork.example/2",
            &key(&ROTATED),
        );
        let forked = vec![log[0].clone(), other, after];
        assert!(verify(&pin, "resmud", &forked).is_ok());
        let err = repoint(Some(&held), &pin, "resmud", &forked).unwrap_err();
        assert_eq!(
            err,
            DelegationError::Fork {
                namespace: "resmud".into(),
                seq: 2
            }
        );
        assert!(reason(err).contains("the namespace stays where it is"));
    }

    #[test]
    fn a_leaked_pin_rewrites_for_a_fresh_resolver() {
        let pin = key(&HOLDER);
        // Whoever holds the pinned key signs a different record 0 pointing elsewhere.
        let thief = Delegation::signed(
            &HOLDER,
            "resmud",
            None,
            "https://thief.example/",
            &key(&ROTATED),
        );
        let outcome = repoint(None, &pin, "resmud", &[thief]).unwrap();
        match outcome {
            Repoint::Moved(head) => assert_eq!(head.resolver, "https://thief.example/"),
            other => panic!("a resolver with no head accepts the log: {other:?}"),
        }
    }

    #[test]
    fn keys_parse_and_print_the_same() {
        let pin = key(&HOLDER);
        assert_eq!(RecoveryKey::parse(&pin.to_string()).unwrap(), pin);
        assert!(RecoveryKey::parse("ed25519:abcd")
            .unwrap_err()
            .contains("64 hex digits"));
        assert!(RecoveryKey::parse("rsa:00")
            .unwrap_err()
            .contains("must begin `ed25519:`"));
        let upper = pin
            .to_string()
            .to_uppercase()
            .replace("ED25519:", "ed25519:");
        assert!(RecoveryKey::parse(&upper).is_err(), "one spelling per key");
    }
}
