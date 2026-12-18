use super::{GuestResourceTable, Resource, ResourceCount, Timer};
use isoplane_contracts::guest::native_io::{Error, ResourceKind};
use std::collections::{BTreeMap, BTreeSet};

impl GuestResourceTable {
    /// The resources initialization leaves for the template, at `now` on the
    /// reactor's clock.
    pub(in crate::wasm_sandbox) fn prepared(
        &self,
        now: tokio::time::Instant,
    ) -> Result<isoplane_contracts::guest::native_io::PreparedResources, Error> {
        if self.revoked {
            return Err(Error::InvalidState("resource owner closed"));
        }
        #[cfg(feature = "rust-guests")]
        if self.has_bodies() {
            return Err(Error::InvalidState(
                "a live HTTP response cannot be captured",
            ));
        }
        let mut retained = BTreeMap::<&'static str, usize>::new();
        let mut ready_pollables = Vec::new();
        let mut pending_timers = Vec::new();
        for (&handle, resource) in &self.entries {
            let kind = match resource {
                Resource::Network => continue,
                Resource::Timer(timer) => {
                    match timer.deadline.filter(|&deadline| deadline > now) {
                        Some(deadline) => pending_timers.push(
                            isoplane_contracts::guest::native_io::PreparedTimer {
                                handle,
                                remaining_ms: u64::try_from(
                                    (deadline - now).as_nanos().div_ceil(1_000_000),
                                )
                                .unwrap_or(u64::MAX),
                            },
                        ),
                        None => ready_pollables.push(handle),
                    }
                    continue;
                }
                Resource::Source { source, .. } => match source.kind() {
                    ResourceKind::Addresses => {
                        "initialization retains a DNS result; dispose it before capture"
                    }
                    ResourceKind::Tcp => {
                        "initialization retains a TCP socket; dispose it before capture"
                    }
                    ResourceKind::Input => {
                        "initialization retains an input stream; dispose it before capture"
                    }
                    ResourceKind::Output => {
                        "initialization retains an output stream; dispose it before capture"
                    }
                    _ => "initialization retains a live host resource; dispose it before capture",
                },
                Resource::Error(_) => {
                    "initialization retains a stream error; dispose it before capture"
                }
                Resource::Subscription(_) => {
                    "initialization retains a readiness subscription; dispose it before capture"
                }
            };
            *retained.entry(kind).or_default() += 1;
        }
        if let Some((&kind, _)) = retained.first_key_value() {
            tracing::warn!(
                ?retained,
                "initialization capture refused retained native resources"
            );
            return Err(Error::InvalidState(kind));
        }
        Ok(isoplane_contracts::guest::native_io::PreparedResources {
            next_handle: self.next,
            network: self.network,
            ready_pollables,
            pending_timers,
        })
    }

    /// Restores the template's resources in an instance activated at `now` on
    /// the reactor's clock.
    pub(in crate::wasm_sandbox) fn restore_prepared(
        &mut self,
        prepared: &isoplane_contracts::guest::native_io::PreparedResources,
        now: tokio::time::Instant,
    ) -> Result<(), Error> {
        if self.revoked {
            return Err(Error::InvalidState("resource owner closed"));
        }
        if let Some(previous) = &self.prepared {
            return if previous == prepared {
                Ok(())
            } else {
                Err(Error::InvalidState(
                    "retained native resources belong to a different template",
                ))
            };
        }
        #[cfg(feature = "rust-guests")]
        if self.bodies.used() {
            return Err(Error::InvalidState("resources must be restored before use"));
        }
        if !self.entries.is_empty() || self.next != 1 {
            return Err(Error::InvalidState(
                "native resources must be restored before use",
            ));
        }
        let timers = prepared
            .ready_pollables
            .len()
            .saturating_add(prepared.pending_timers.len());
        if timers > isoplane_contracts::guest::native_io::MAX_TIMERS {
            return Err(Error::ResourceLimit);
        }
        let count = timers.saturating_add(usize::from(prepared.network.is_some()));
        self.reserve(ResourceCount(count))?;
        let handles: BTreeSet<_> = prepared
            .network
            .iter()
            .chain(&prepared.ready_pollables)
            .chain(prepared.pending_timers.iter().map(|timer| &timer.handle))
            .copied()
            .collect();
        if prepared.next_handle == 0
            || handles.len() != count
            || handles
                .iter()
                .any(|handle| handle.0 == 0 || handle.0 >= prepared.next_handle)
        {
            return Err(Error::InvalidState(
                "invalid prepared native handle sequence",
            ));
        }
        // A native duration is an unsigned nanosecond count. Convert and check
        // every deadline before committing even the network record.
        let deadlines = prepared
            .pending_timers
            .iter()
            .map(|timer| {
                if timer.remaining_ms == 0 || timer.remaining_ms > u64::MAX.div_ceil(1_000_000) {
                    return Err(Error::InvalidState("invalid prepared timer duration"));
                }
                now.checked_add(std::time::Duration::from_millis(timer.remaining_ms))
                    .map(|deadline| (timer.handle, deadline))
                    .ok_or(Error::InvalidState("prepared timer overflow"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(handle) = prepared.network {
            self.entries.insert(handle, Resource::Network);
        }
        for &handle in &prepared.ready_pollables {
            self.entries.insert(
                handle,
                Resource::Timer(Timer {
                    deadline: None,
                    wake: None,
                }),
            );
        }
        for (handle, deadline) in deadlines {
            self.entries.insert(
                handle,
                Resource::Timer(Timer {
                    deadline: Some(deadline),
                    wake: None,
                }),
            );
        }
        self.next = prepared.next_handle;
        self.network = prepared.network;
        self.prepared = Some(prepared.clone());
        Ok(())
    }
}
