//! What a transaction depends on besides its rows: roles and facts (spec §5.2).
//!
//! A **role** is a named duty that one writer has at a time, for example to
//! feed a partition with live data. Whoever claims it last has it, under the
//! next epoch. A transaction that names its claims is refused once one of them
//! has been taken over, and it is checked against exactly the version that it
//! follows. The table keeps each role as a fact, so nothing else has to agree.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::clock::Deadline;
use crate::codec::DurableKey;
use crate::commit::Outcome;
use crate::error::{Error, Result};
use crate::lease::WriterId;
use crate::publisher::{Batch, Publisher};
use crate::service::Facts;
use crate::table::Snapshot;

/// A role as one writer has claimed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleClaim {
    /// The role.
    pub role: String,
    /// How many times it had changed hands by then, this time included.
    pub epoch: u64,
    /// The writer that claimed it.
    pub holder: WriterId,
}

/// Under which conditions a transaction is committed, and what else it changes.
/// The default has no conditions and changes nothing.
#[derive(Clone, Debug, Default)]
pub struct Terms {
    /// New values of facts, which land with the rows.
    ///
    /// Such a fact has to be absent, or to have the new value already, unless
    /// its earlier value is given in `expected`.
    pub facts: Facts,
    /// The values that facts must still have. `None` when one must be absent.
    pub expected: Facts,
    /// The roles that the writer must still have.
    pub claims: Vec<RoleClaim>,
    /// The transaction is only sent before this time.
    pub deadline: Option<Deadline>,
}

/// The value of the fact that keeps a role.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Held {
    epoch: u64,
    holder: WriterId,
}

/// The name of the fact that keeps a role. The parts of the names of facts are
/// divided by slashes, so those of the role are escaped.
fn fact_of(role: &str) -> String {
    format!("role/{}", role.replace('%', "%25").replace('/', "%2F"))
}

fn held<K: DurableKey>(snapshot: &Snapshot<K>, role: &str) -> Result<Option<Held>> {
    let name = fact_of(role);
    let value = snapshot.facts().get(&name);
    value
        .map(|value| serde_json::from_str(value).map_err(|error| Error::corrupt(&name, error)))
        .transpose()
}

fn fenced(role: &str, epoch: u64, last: Option<Held>) -> Error {
    Error::Fenced {
        role: Some(role.to_owned()),
        epoch,
        current: last.as_ref().map_or(0, |last| last.epoch),
        holder: last.map(|last| last.holder.to_string()),
    }
}

impl<K: DurableKey> Publisher<K> {
    /// Claims all these roles in one transaction without data, or none.
    ///
    /// Each comes with the epoch after which it is claimed. When another one is
    /// the last by now, the call ends with [`Error::Fenced`] for the first such
    /// role. 0 is for a role that nobody has had, and `None` claims it from
    /// whoever has it.
    ///
    /// Claiming a role that this writer still holds changes nothing, and there is
    /// no new version when nothing is left to claim. After a lost answer, a
    /// repeated claim with `None` also takes the role back from whoever has
    /// claimed it since. With a number it ends with [`Error::Fenced`] then.
    pub async fn claim(&mut self, roles: &BTreeMap<String, Option<u64>>) -> Result<Vec<RoleClaim>> {
        let holder = self.writer();
        for _ in 0..self.max_commit_attempts() {
            self.refresh().await?;
            let mut claims = Vec::new();
            let mut facts = Facts::new();
            for (role, after) in roles {
                let last = held(self.snapshot(), role)?;
                let current = last.as_ref().map_or(0, |last| last.epoch);
                let epoch = if last.as_ref().is_some_and(|last| last.holder == holder) {
                    current
                } else {
                    if let Some(after) = after
                        && *after != current
                    {
                        return Err(fenced(role, *after, last));
                    }
                    let held = Held {
                        epoch: current + 1,
                        holder,
                    };
                    facts.insert(fact_of(role), Some(serde_json::to_string(&held)?));
                    held.epoch
                };
                claims.push(RoleClaim {
                    role: role.clone(),
                    epoch,
                    holder,
                });
            }
            if facts.is_empty() {
                return Ok(claims);
            }
            let actions = self.publication(Batch::default(), &facts).await?;
            if self.commit("PERPER CLAIM", actions).await? == Outcome::Committed {
                self.refresh().await?;
                return Ok(claims);
            }
        }
        Err(self.contention())
    }

    /// Checks the roles, and then the facts, against the current snapshot.
    pub(crate) fn check_terms(&self, terms: &Terms) -> Result<()> {
        let mut claims: Vec<&RoleClaim> = terms.claims.iter().collect();
        claims.sort_by_key(|claim| &claim.role);
        for claim in claims {
            if claim.holder != self.writer() {
                return Err(Error::InvalidInput(format!(
                    "the role `{}` was claimed by the writer {}, not by {}",
                    claim.role,
                    claim.holder,
                    self.writer()
                )));
            }
            let last = held(self.snapshot(), &claim.role)?;
            let is_held = |last: &Held| (last.epoch, last.holder) == (claim.epoch, claim.holder);
            if !last.as_ref().is_some_and(is_held) {
                return Err(fenced(&claim.role, claim.epoch, last));
            }
        }
        let facts = self.snapshot().facts();
        let changed = |name: &String, expected: &Option<String>| Error::FactChanged {
            name: name.clone(),
            expected: expected.clone(),
            found: facts.get(name).cloned(),
        };
        for (name, expected) in &terms.expected {
            if facts.get(name) != expected.as_ref() {
                return Err(changed(name, expected));
            }
        }
        for (name, value) in &terms.facts {
            let found = facts.get(name);
            if found.is_some() && found != value.as_ref() && !terms.expected.contains_key(name) {
                return Err(changed(name, &None));
            }
        }
        Ok(())
    }
}
