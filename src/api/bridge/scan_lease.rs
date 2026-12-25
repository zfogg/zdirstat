//! Exclusive ownership of a stateful direct-source scan generation.
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct ScanToken(String);
impl ScanToken {
    pub(super) fn valid(&self) -> bool {
        self.0.len() == 32 && self.0.bytes().all(|byte| byte.is_ascii_hexdigit())
    }
}

impl std::fmt::Debug for ScanToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

struct Lease {
    instance: String,
    token: ScanToken,
    owner: Option<u64>,
    consumed: bool,
    recovery_only: bool,
    cancelled: Arc<AtomicBool>,
    feed: Option<Arc<tokio::sync::Mutex<super::SharedDirectCursor>>>,
}

#[derive(Default)]
pub(super) struct ScanLeases {
    next_owner: AtomicU64,
    roots: Mutex<BTreeMap<PathBuf, Lease>>,
}

impl ScanLeases {
    pub fn owner(&self) -> io::Result<u64> {
        self.next_owner
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value.checked_add(1)
            })
            .map(|value| value + 1)
            .map_err(|_| io::Error::other("bridge session IDs exhausted"))
    }

    pub fn claim(&self, owner: u64, root: &Path, instance: &str) -> io::Result<ScanToken> {
        if owner == 0
            || !root.is_absolute()
            || root.as_os_str().len() > super::super::direct::mft::MAX_DIRECT_ROOT_BYTES
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            || instance.len() != 32
            || !instance.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid direct scan lease",
            ));
        }
        let mut roots = self
            .roots
            .lock()
            .map_err(|_| io::Error::other("direct scan lease lock unavailable"))?;
        if let Some(lease) = roots.get(root)
            && lease.instance == instance
        {
            return if lease.owner.is_some() {
                Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "direct scan is already owned",
                ))
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "direct scan generation must be restarted",
                ))
            };
        }
        if !roots.contains_key(root) && roots.len() >= super::super::direct::mft::MAX_DIRECT_ROOTS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "direct scan lease limit reached",
            ));
        }
        let mut bytes = [0u8; 16];
        super::super::listener::tls_provider()
            .secure_random
            .fill(&mut bytes)
            .map_err(|_| io::Error::other("cannot generate direct scan lease"))?;
        let token = ScanToken(hex::encode(bytes));
        let previous = roots.insert(
            root.to_owned(),
            Lease {
                instance: instance.to_owned(),
                token: token.clone(),
                owner: Some(owner),
                consumed: false,
                recovery_only: false,
                cancelled: Arc::new(AtomicBool::new(false)),
                feed: None,
            },
        );
        if let Some(previous) = previous {
            previous.cancelled.store(true, Ordering::Release);
        }
        Ok(token)
    }

    /// Take over an abandoned consumed generation only to replace it. Its
    /// partial cursor must never be exposed to the new owner.
    pub fn recover(&self, owner: u64, root: &Path, instance: &str) -> io::Result<ScanToken> {
        if owner == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut roots = self
            .roots
            .lock()
            .map_err(|_| io::Error::other("direct scan lease lock unavailable"))?;
        let lease = roots
            .get_mut(root)
            .filter(|lease| lease.instance == instance && lease.owner.is_none() && lease.consumed)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::WouldBlock, "direct scan cannot be recovered")
            })?;
        let mut bytes = [0u8; 16];
        super::super::listener::tls_provider()
            .secure_random
            .fill(&mut bytes)
            .map_err(|_| io::Error::other("cannot generate direct scan lease"))?;
        lease.token = ScanToken(hex::encode(bytes));
        lease.owner = Some(owner);
        lease.recovery_only = true;
        lease.cancelled = Arc::new(AtomicBool::new(false));
        Ok(lease.token.clone())
    }

    pub fn admit(
        &self,
        root: &Path,
        instance: &str,
        token: &ScanToken,
        consume: bool,
    ) -> Option<Arc<AtomicBool>> {
        let Ok(mut roots) = self.roots.lock() else {
            return None;
        };
        let lease = roots.get_mut(root)?;
        if lease.instance != instance
            || lease.owner.is_none()
            || lease.recovery_only
            || lease.token.0 != token.0
        {
            return None;
        }
        if consume {
            lease.consumed = true;
        }
        Some(lease.cancelled.clone())
    }

    /// A lease shares one bounded subscriber across its authenticated request
    /// connections. It is created only when the first scan is requested.
    pub fn feed(
        &self,
        root: &Path,
        instance: &str,
        token: &ScanToken,
        create: impl FnOnce() -> io::Result<Option<super::DirectFeed>>,
    ) -> io::Result<Arc<tokio::sync::Mutex<super::SharedDirectCursor>>> {
        let mut roots = self
            .roots
            .lock()
            .map_err(|_| io::Error::other("direct scan lease lock unavailable"))?;
        let lease = roots
            .get_mut(root)
            .filter(|lease| {
                lease.instance == instance
                    && lease.owner.is_some()
                    && !lease.recovery_only
                    && lease.token.0 == token.0
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "direct scan lease is stale",
                )
            })?;
        if let Some(feed) = &lease.feed {
            return Ok(feed.clone());
        }
        let feed = create()?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::WouldBlock, "direct traversal is not ready")
        })?;
        let feed = Arc::new(tokio::sync::Mutex::new(super::SharedDirectCursor::new(
            feed,
        )));
        lease.feed = Some(feed.clone());
        Ok(feed)
    }

    /// Only the current scan owner can authorize replacing its generation.
    pub fn may_restart(&self, root: &Path, instance: &str, token: Option<&ScanToken>) -> bool {
        let Ok(mut roots) = self.roots.lock() else {
            return false;
        };
        match roots.get_mut(root) {
            None => false,
            Some(lease) if lease.instance != instance => false,
            Some(lease) if lease.owner.is_none() => false,
            Some(lease) => {
                let allowed = token.is_some_and(|token| token.0 == lease.token.0);
                // Even if the owner disconnects during admission, nobody may
                // claim this generation while its replacement is starting.
                if allowed {
                    lease.consumed = true;
                    lease.recovery_only = true;
                    lease.feed = None;
                    lease.cancelled.store(true, Ordering::Release);
                }
                allowed
            }
        }
    }

    pub fn release_owner(&self, owner: u64) {
        if let Ok(mut roots) = self.roots.lock() {
            roots.retain(|_, lease| {
                if lease.owner == Some(owner) {
                    lease.cancelled.store(true, Ordering::Release);
                    lease.owner = None;
                    lease.feed = None;
                    lease.consumed
                } else {
                    true
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consumed_generations_require_restart_after_owner_disconnects() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let leases = ScanLeases::default();
        let first = leases.owner().unwrap();
        let second = leases.owner().unwrap();
        let instance = "a".repeat(32);
        let token = leases.claim(first, &root, &instance).unwrap();
        assert!(leases.claim(first, &root, &instance).is_err());
        assert!(leases.recover(second, &root, &instance).is_err());
        assert!(!leases.may_restart(&root, &instance, None));
        assert!(leases.claim(second, &root, &instance).is_err());
        assert!(leases.admit(&root, &instance, &token, false).is_some());
        leases.release_owner(first);
        assert!(leases.admit(&root, &instance, &token, false).is_none());
        let token = leases.claim(second, &root, &instance).unwrap();
        let cancelled = leases.admit(&root, &instance, &token, true).unwrap();
        assert!(leases.may_restart(&root, &instance, Some(&token)));
        assert!(leases.claim(second, &root, &instance).is_err());
        leases.release_owner(second);
        assert!(cancelled.load(Ordering::Acquire));
        assert!(!leases.may_restart(&root, &instance, None));
        assert!(leases.claim(first, &root, &instance).is_err());
        let recovery = leases.recover(first, &root, &instance).unwrap();
        assert!(leases.admit(&root, &instance, &recovery, false).is_none());
        assert!(leases.recover(second, &root, &instance).is_err());
        assert!(leases.may_restart(&root, &instance, Some(&recovery)));
        leases.release_owner(first);
        let next = "b".repeat(32);
        let replacement = leases.claim(first, &root, &next).unwrap();
        assert!(leases.admit(&root, &instance, &token, true).is_none());
        assert!(leases.admit(&root, &next, &replacement, true).is_some());
        assert_eq!(format!("{replacement:?}"), "[redacted]");
    }

    #[test]
    fn replacement_generation_cancels_the_old_owner() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let leases = ScanLeases::default();
        let owner = leases.owner().unwrap();
        let old = leases.claim(owner, &root, &"a".repeat(32)).unwrap();
        let cancelled = leases.admit(&root, &"a".repeat(32), &old, true).unwrap();
        let replacement = leases
            .claim(leases.owner().unwrap(), &root, &"b".repeat(32))
            .unwrap();
        assert!(cancelled.load(Ordering::Acquire));
        assert!(leases.admit(&root, &"a".repeat(32), &old, false).is_none());
        assert!(
            leases
                .admit(&root, &"b".repeat(32), &replacement, true)
                .is_some()
        );
    }
}
