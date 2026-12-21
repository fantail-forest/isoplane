use crate::wasm_sandbox::{
    api::{NativeIo, OperationKind, ReactorWork},
    resources::{HandleAccess, Readiness, ResourceCount},
};
use isoplane_contracts::guest::native_io::{Error, ResourceHandle, ResourceKind};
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
        owner: NativeIo<'_>,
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

    pub(super) fn next(
        handles: &mut HandleAccess<'_>,
        id: ResourceHandle,
    ) -> Result<Option<IpAddr>, Error> {
        let answer = handles.borrow::<Self>(id)?.answer.clone();
        let mut state = answer.lock();
        match &mut *state {
            Answer::Waiting => Err(Error::WouldBlock),
            Answer::Resolved(Ok(addresses)) => {
                if let Some(&address) = addresses.front() {
                    handles.remember(address)?;
                }
                Ok(addresses.pop_front())
            }
            Answer::Resolved(Err(error)) => Err(error.clone()),
            Answer::Closed => Err(Error::InvalidState("DNS stream was dropped")),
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

    fn arm(&mut self, scope: NativeIo<'_>) -> Result<(), Error> {
        if self.registration.is_some() {
            return Ok(());
        }
        let runtime = scope
            .reactor
            .ok_or(Error::Unsupported("DNS without reactor"))?;
        let answer = self.answer.clone();
        let owner = scope.connection.clone();
        let name = self.name.clone();
        let maximum = self.maximum;
        let context = runtime.connections().clone();
        self.registration = ReactorWork::launch(runtime, OperationKind::Socket, async move {
            let result = context
                .resolve_name(&name, &owner)
                .await
                .map_err(Error::from)
                .and_then(|addresses| bounded_answer(addresses, maximum));
            if let Err(error) = &result {
                tracing::warn!(tenant=%owner.tenant(),instance=%owner.instance(),%error,"outbound DNS failed");
            }
            let mut state = answer.lock();
            if !matches!(*state, Answer::Waiting) {
                return false;
            }
            *state = Answer::Resolved(result);
            true
        })?;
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
