use super::{EgressError, Reach};
use crate::wasm_sandbox::{
    api::{OperationKind, ReactorWork, ResourceOwner},
    resources::{Readiness, ResourceCount},
};
use isoplane_contracts::guest::native_io::{Error, ResourceKind};
use parking_lot::Mutex;
use std::{collections::VecDeque, net::IpAddr, sync::Arc};

enum Answer {
    Waiting,
    Resolved(Result<VecDeque<IpAddr>, Error>),
    Closed,
}

pub(super) struct Lookup {
    answer: Arc<Mutex<Answer>>,
    name: String,
    maximum: ResourceCount,
    registration: Option<ReactorWork>,
}

impl Lookup {
    pub(super) fn start(
        name: String,
        maximum: ResourceCount,
        owner: &dyn ResourceOwner,
    ) -> Result<Self, Error> {
        let mut lookup = Self {
            answer: Arc::new(Mutex::new(Answer::Waiting)),
            name,
            maximum,
            registration: None,
        };
        lookup.arm(owner)?;
        Ok(lookup)
    }

    pub(super) fn peek(&self) -> Result<Option<IpAddr>, Error> {
        match &*self.answer.lock() {
            Answer::Waiting => Err(Error::WouldBlock),
            Answer::Resolved(Ok(addresses)) => Ok(addresses.front().copied()),
            Answer::Resolved(Err(error)) => Err(error.clone()),
            Answer::Closed => Err(Error::InvalidState("DNS stream was dropped")),
        }
    }

    pub(super) fn advance(&mut self) {
        if let Answer::Resolved(Ok(addresses)) = &mut *self.answer.lock() {
            addresses.pop_front();
        }
    }
}

impl Readiness for Lookup {
    fn kind(&self) -> ResourceKind {
        ResourceKind::Addresses
    }

    fn ready(&self) -> Result<bool, Error> {
        Ok(!matches!(*self.answer.lock(), Answer::Waiting))
    }

    fn arm(&mut self, owner: &dyn ResourceOwner) -> Result<(), Error> {
        if self.registration.is_some() {
            return Ok(());
        }
        let runtime = owner
            .runtime()
            .ok_or(Error::Unsupported("DNS without reactor"))?;
        let answer = self.answer.clone();
        let allowlist = owner.reach().allowlist.map(<[String]>::to_vec);
        let exceptions = owner.reach().exceptions.to_vec();
        let tenant = owner.tenant().to_owned();
        let instance = owner.instance();
        let name = self.name.clone();
        let maximum = self.maximum;
        let context = runtime.clone();
        self.registration = ReactorWork::launch(
            &runtime,
            OperationKind::Task,
            isoplane_contracts::guest::native_io::canonical::SOCKET_IMPORT,
            async move {
                let result = context
                    .egress
                    .resolve_name(
                        &name,
                        Reach {
                            allowlist: allowlist.as_deref(),
                            exceptions: &exceptions,
                        },
                    )
                    .await
                    .map_err(|error| match error {
                        EgressError::Denied(reason) => {
                            #[cfg(any(test, feature = "test-util"))]
                            context.record_denial();
                            Error::Denied(reason.to_string())
                        }
                        EgressError::Dns(error) => Error::Dns {
                            kind: error.kind(),
                            message: error.to_string(),
                        },
                    })
                    .and_then(|addresses| bounded_answer(addresses, maximum));
                if let Err(error) = &result {
                    tracing::warn!(%tenant,%instance,%error,"outbound DNS failed");
                }
                let mut state = answer.lock();
                if !matches!(*state, Answer::Waiting) {
                    return false;
                }
                *state = Answer::Resolved(result);
                true
            },
        )?;
        Ok(())
    }
}

impl Drop for Lookup {
    fn drop(&mut self) {
        *self.answer.lock() = Answer::Closed;
    }
}

fn bounded_answer(
    addresses: Vec<IpAddr>,
    maximum: ResourceCount,
) -> Result<VecDeque<IpAddr>, Error> {
    if addresses.len() > maximum.0 {
        Err(Error::ResourceLimit)
    } else {
        Ok(VecDeque::from(addresses))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_oversized_dns_answer_is_refused_without_retaining_a_partial_answer() {
        let addresses = vec![
            IpAddr::from([93, 184, 216, 34]),
            IpAddr::from([93, 184, 216, 35]),
        ];
        assert!(
            matches!(
                bounded_answer(addresses, ResourceCount(1)),
                Err(Error::ResourceLimit)
            ),
            "DNS must reject an answer larger than the instance resource budget"
        );
    }
}
