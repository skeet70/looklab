// SPDX-License-Identifier: AGPL-3.0-or-later
//! In-memory token buckets. Never keyed by an address.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Instant;

use sha2::Digest as _;

use crate::ids::{CredentialId, RawCredentialId};

const MAX_BUCKETS: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    Upload,
    Session,
    SessionRevoke,
    Withdraw,
    Admin,
    Endorse,
    Root,
    Moderation,
    Proposal,
    Confirmation,
    ProposalThread,
    FixtureUpload,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RateKey {
    Nonce,
    Registration,
    PublicRead,
    GlobalUpload,
    GlobalSigned,
    ClientError,
    Action {
        action: Action,
        credential: CredentialId,
    },
    SignIn(RawCredentialId),
}

impl RateKey {
    const fn quota(&self) -> Quota {
        match self {
            Self::Nonce => Quota {
                capacity: 300.0,
                refill_per_second: 5.0,
            },
            Self::Registration => Quota {
                capacity: 60.0,
                refill_per_second: 1.0,
            },
            Self::GlobalUpload => Quota {
                capacity: 60.0,
                refill_per_second: 2.0,
            },
            Self::GlobalSigned => Quota {
                capacity: 120.0,
                refill_per_second: 4.0,
            },
            Self::PublicRead => Quota {
                capacity: 120.0,
                refill_per_second: 8.0,
            },
            Self::ClientError => Quota {
                capacity: 60.0,
                refill_per_second: 1.0,
            },
            Self::SignIn(_) => Quota {
                capacity: 20.0,
                refill_per_second: 0.1,
            },
            Self::Action { action, .. } => match action {
                Action::Upload => Quota {
                    capacity: 30.0,
                    refill_per_second: 0.2,
                },
                Action::Session
                | Action::SessionRevoke
                | Action::Withdraw
                | Action::Admin
                | Action::Endorse
                | Action::Root => Quota {
                    capacity: 20.0,
                    refill_per_second: 0.1,
                },
                Action::Moderation => Quota {
                    capacity: 120.0,
                    refill_per_second: 1.0,
                },
                Action::Proposal => Quota {
                    capacity: 10.0,
                    refill_per_second: 0.02,
                },
                Action::Confirmation => Quota {
                    capacity: 30.0,
                    refill_per_second: 0.1,
                },
                Action::ProposalThread => Quota {
                    capacity: 60.0,
                    refill_per_second: 1.0,
                },
                Action::FixtureUpload => Quota {
                    capacity: 10.0,
                    refill_per_second: 0.05,
                },
            },
        }
    }
}

impl core::fmt::Display for RateKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let action = |action: Action| match action {
            Action::Upload => "upload",
            Action::Session => "session",
            Action::SessionRevoke => "session-revoke",
            Action::Withdraw => "withdraw",
            Action::Admin => "admin",
            Action::Endorse => "endorse",
            Action::Root => "root",
            Action::Moderation => "moderation",
            Action::Proposal => "proposal",
            Action::Confirmation => "confirmation",
            Action::ProposalThread => "proposal-thread",
            Action::FixtureUpload => "fixture-upload",
        };
        match self {
            Self::Nonce => f.write_str("nonce"),
            Self::Registration => f.write_str("registration"),
            Self::PublicRead => f.write_str("public-read"),
            Self::GlobalUpload => f.write_str("upload"),
            Self::GlobalSigned => f.write_str("signed"),
            Self::ClientError => f.write_str("client-errors"),
            Self::SignIn(id) => {
                let digest = sha2::Sha256::digest(id.as_slice());
                write!(f, "session:sign-in:{}", hex(&digest[..8]))
            }
            Self::Action {
                action: a,
                credential,
            } => {
                let digest = sha2::Sha256::digest(credential.as_str().as_bytes());
                write!(f, "{}:action:{}", action(*a), hex(&digest[..8]))
            }
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[derive(Debug, Clone, Copy)]
struct Quota {
    capacity: f64,
    refill_per_second: f64,
}

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
    quota: Quota,
}

#[derive(Debug, Default)]
pub struct RateLimiter {
    buckets: Mutex<Buckets>,
}

#[derive(Debug, Default)]
struct Buckets {
    buckets: HashMap<String, Bucket>,
    order: VecDeque<String>,
    #[cfg(test)]
    test_now: Option<Instant>,
}

impl RateLimiter {
    pub fn check(&self, key: &RateKey) -> bool {
        self.check_with_retry(key).is_ok()
    }

    /// Consume one token, or report the minimum whole-second wait at the
    /// observed refill rate. A wait is advisory, not a token reservation.
    /// A poisoned limiter fails closed without a known refill deadline.
    pub(crate) fn check_with_retry(&self, key: &RateKey) -> Result<(), Option<u64>> {
        let Ok(mut state) = self.buckets.lock() else {
            return Err(None);
        };
        #[cfg(test)]
        let now = state.test_now.unwrap_or_else(Instant::now);
        #[cfg(not(test))]
        let now = Instant::now();
        state.check(key, now)
    }

    #[cfg(test)]
    pub(crate) fn set_test_time(&self, now: Instant) {
        self.buckets.lock().expect("test limiter").test_now = Some(now);
    }
}

impl Buckets {
    fn check(&mut self, key: &RateKey, now: Instant) -> Result<(), Option<u64>> {
        let quota = key.quota();
        let name = key.to_string();
        if !self.buckets.contains_key(&name) {
            self.evict_one();
            self.buckets.insert(
                name.clone(),
                Bucket {
                    tokens: quota.capacity,
                    last: now,
                    quota,
                },
            );
            self.order.push_back(name.clone());
        }
        let bucket = self
            .buckets
            .get_mut(&name)
            .expect("bucket inserted or present");
        let elapsed = now.duration_since(bucket.last).as_secs_f64();
        bucket.tokens =
            (bucket.tokens + elapsed * bucket.quota.refill_per_second).min(bucket.quota.capacity);
        bucket.last = now;
        if bucket.tokens < 1.0 {
            let seconds = ((1.0 - bucket.tokens) / bucket.quota.refill_per_second).ceil() as u64;
            return Err(Some(seconds));
        }
        bucket.tokens -= 1.0;
        Ok(())
    }

    fn evict_one(&mut self) {
        while self.buckets.len() >= MAX_BUCKETS {
            let Some(oldest) = self.order.pop_front() else {
                self.buckets.clear();
                return;
            };
            self.buckets.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn upload_retry_reports_rounded_wait_without_spending_tokens() {
        let now = Instant::now();
        let mut buckets = Buckets::default();
        let credential = RateKey::Action {
            action: Action::Upload,
            credential: CredentialId::new(),
        };
        for _ in 0..30 {
            assert_eq!(buckets.check(&credential, now), Ok(()));
        }
        assert_eq!(buckets.check(&credential, now), Err(Some(5)));
        assert_eq!(
            buckets.check(&credential, now + Duration::from_secs(1)),
            Err(Some(4))
        );
        assert_eq!(
            buckets.check(&credential, now + Duration::from_millis(4500)),
            Err(Some(1))
        );
        assert_eq!(
            buckets.check(&credential, now + Duration::from_millis(5001)),
            Ok(())
        );

        for _ in 0..60 {
            assert_eq!(buckets.check(&RateKey::GlobalUpload, now), Ok(()));
        }
        assert_eq!(buckets.check(&RateKey::GlobalUpload, now), Err(Some(1)));
        assert_eq!(
            buckets.check(&RateKey::GlobalUpload, now + Duration::from_millis(499)),
            Err(Some(1))
        );
        assert_eq!(
            buckets.check(&RateKey::GlobalUpload, now + Duration::from_millis(500)),
            Ok(())
        );
    }
}
