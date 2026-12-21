//! Choose the canonical result area before any effect. Keep the checked
//! address as a guest offset because a list allocation can grow memory.
use crate::wasm_sandbox::abi::{AbiFault, Memory};
use anyhow::{ensure, Result};
use isoplane_contracts::guest::native_io::{
    canonical::{Action, KeepAliveSetting},
    Error, KeepAlive, Response,
};
use std::net::{IpAddr, SocketAddr};

pub(super) struct Reply {
    action: Action,
    pointer: Option<u32>,
    error_offset: Option<usize>,
}

impl Reply {
    pub(super) fn check(
        memory: &mut impl Memory,
        action: Action,
        arguments: &[u64],
    ) -> Result<Self> {
        let (length, error_offset) = match action {
            Action::KeepAlive(setting) => {
                let offset = keep_alive_value_offset(setting);
                (2 * offset, Some(offset))
            }
            Action::BufferSize(_) => (16, Some(BUFFER_SIZE_OFFSET)),
            Action::SetKeepAlive(_)
            | Action::SetBufferSize(_)
            | Action::Connect
            | Action::Shutdown => (2, Some(1)),
            Action::CreateTcp | Action::Resolve => (8, Some(4)),
            Action::FinishConnect => (12, Some(4)),
            Action::NextAddress => (22, Some(2)),
            Action::SocketAddress { .. } => (36, Some(4)),
            Action::Reject { error_offset, .. } => (error_offset + 1, Some(error_offset)),
            Action::ErrorCode => (2, None),
            Action::ErrorMessage | Action::Poll => (8, None),
            Action::Read => (12, None),
            Action::NoDelay
            | Action::Network
            | Action::TrySendWithErrorCode
            | Action::Subscribe
            | Action::Timer { .. }
            | Action::Ready
            | Action::Drop(_)
            | Action::Trap => {
                return Ok(Self {
                    action,
                    pointer: None,
                    error_offset: None,
                })
            }
        };
        let raw = arguments
            .last()
            .ok_or(AbiFault::InvalidStatus("native result pointer missing"))?;
        let pointer = u32::try_from(*raw)
            .map_err(|_| AbiFault::InvalidMemory("native result address overflow"))?;
        memory.check(pointer, length)?;
        Ok(Self {
            action,
            pointer: Some(pointer),
            error_offset,
        })
    }

    fn write(self, memory: &mut impl Memory, bytes: &[u8]) -> Result<u64> {
        let pointer = self
            .pointer
            .ok_or(AbiFault::InvalidStatus("missing native result area"))?;
        memory.write(pointer, bytes)?;
        Ok(0)
    }

    pub(super) fn reject(self, memory: &mut impl Memory, code: u8) -> Result<u64> {
        let offset = self
            .error_offset
            .ok_or(AbiFault::InvalidStatus("missing native error layout"))?;
        let mut bytes = [0; 16];
        bytes[0] = 1;
        bytes[offset] = code;
        self.write(memory, &bytes[..=offset])
    }

    pub(super) fn deliver(
        self,
        ctx: &mut impl Memory,
        result: Result<Response, Error>,
    ) -> Result<u64> {
        match result {
            Ok(Response::NoDelay(enabled)) => Ok(u64::from(enabled)),
            Ok(Response::KeepAlive(effective)) => {
                // A setter's `result<_, error-code>` is the ok discriminant and
                // its padding; a getter's carries the value it read.
                let mut record = [0; 16];
                let length = if let Action::KeepAlive(setting) = self.action {
                    write_keep_alive_value(&mut record, setting, effective)
                } else {
                    2
                };
                self.write(ctx, &record[..length])
            }
            Ok(Response::BufferSize(size)) => {
                // As for keep-alive: a setter's record is the ok discriminant and
                // its padding; a getter's carries the size at its u64 alignment.
                let mut record = [0; 16];
                let length = if matches!(self.action, Action::BufferSize(_)) {
                    record[BUFFER_SIZE_OFFSET..].copy_from_slice(&size.0.to_le_bytes());
                    record.len()
                } else {
                    2
                };
                self.write(ctx, &record[..length])
            }
            Ok(Response::Done) => {
                if self.pointer.is_some() {
                    return self.write(ctx, &[0, 0]);
                }
                Ok(0)
            }
            Ok(Response::Handle(handle)) => {
                if self.pointer.is_some() {
                    let mut bytes = [0; 8];
                    bytes[4..].copy_from_slice(&handle.0.to_le_bytes());
                    self.write(ctx, &bytes)
                } else {
                    Ok(u64::from(handle.0))
                }
            }
            Ok(Response::Streams { input, output }) => {
                let mut bytes = [0; 12];
                bytes[4..8].copy_from_slice(&input.0.to_le_bytes());
                bytes[8..12].copy_from_slice(&output.0.to_le_bytes());
                self.write(ctx, &bytes)
            }
            Ok(Response::Ready(ready)) => Ok(u64::from(ready)),
            Ok(Response::SocketAddress(address)) => {
                let mut record = [0; 36];
                record[8..10].copy_from_slice(&address.port().to_le_bytes());
                match address {
                    SocketAddr::V4(address) => {
                        record[10..14].copy_from_slice(&address.ip().octets())
                    }
                    SocketAddr::V6(address) => {
                        record[4] = 1;
                        record[12..16].copy_from_slice(&address.flowinfo().to_le_bytes());
                        for (index, segment) in address.ip().segments().into_iter().enumerate() {
                            record[16 + index * 2..18 + index * 2]
                                .copy_from_slice(&segment.to_le_bytes());
                        }
                        record[32..].copy_from_slice(&address.scope_id().to_le_bytes());
                    }
                }
                self.write(ctx, &record)
            }
            Ok(Response::Address(address)) => {
                let mut record = [0; 22];
                if let Some(address) = address {
                    record[2] = 1;
                    match address {
                        IpAddr::V4(address) => record[6..10].copy_from_slice(&address.octets()),
                        IpAddr::V6(address) => {
                            record[4] = 1;
                            for (index, segment) in address.segments().into_iter().enumerate() {
                                record[6 + index * 2..8 + index * 2]
                                    .copy_from_slice(&segment.to_le_bytes());
                            }
                        }
                    }
                }
                self.write(ctx, &record)
            }
            Ok(Response::Bytes(bytes)) => {
                let pointer = if bytes.is_empty() {
                    0
                } else {
                    allocate(ctx, &bytes)?
                };
                let mut record = [0; 12];
                let offset = if matches!(self.action, Action::ErrorMessage) {
                    0
                } else {
                    4
                };
                record[offset..offset + 4].copy_from_slice(&pointer.to_le_bytes());
                record[offset + 4..offset + 8]
                    .copy_from_slice(&u32::try_from(bytes.len())?.to_le_bytes());
                self.write(ctx, &record[..offset + 8])
            }
            Ok(Response::Capacity(capacity)) => Ok(capacity.0),
            Ok(Response::Closed) => {
                // stream-error::closed, after the discriminant word.
                let mut record = [0; 12];
                record[0] = 1;
                record[4] = 1;
                self.write(ctx, &record)
            }
            Ok(Response::ErrorCode(code)) => {
                // option<error-code>: the discriminant, then the code.
                self.write(ctx, &[1, code as u8])
            }
            Ok(Response::StreamError(handle)) => {
                // stream-error::last-operation-failed, the error handle after
                // its discriminant.
                let mut record = [0; 12];
                record[0] = 1;
                record[8..].copy_from_slice(&handle.0.to_le_bytes());
                self.write(ctx, &record)
            }
            Ok(Response::ReadyIndexes(indexes)) => {
                let bytes: Vec<_> = indexes
                    .iter()
                    .flat_map(|index| index.to_le_bytes())
                    .collect();
                let pointer = allocate(ctx, &bytes)?;
                let mut record = [0; 8];
                record[..4].copy_from_slice(&pointer.to_le_bytes());
                record[4..].copy_from_slice(&u32::try_from(indexes.len())?.to_le_bytes());
                self.write(ctx, &record)
            }
            Err(error) => {
                if matches!(self.action, Action::NoDelay) {
                    return Ok(u64::MAX);
                }
                if matches!(self.action, Action::TrySendWithErrorCode) {
                    return Ok(if matches!(error, Error::WouldBlock) {
                        isoplane_contracts::guest::native_io::canonical::SEND_PENDING
                    } else {
                        isoplane_contracts::guest::native_io::canonical::send_failure(
                            error.network_error_code(),
                        )
                    });
                }
                if self.error_offset.is_some() {
                    self.reject(ctx, error.network_error_code() as u8)
                } else {
                    Err(error.into())
                }
            }
        }
    }
}

fn allocate(memory: &mut impl Memory, bytes: &[u8]) -> Result<u32> {
    let pointer = memory.allocate(u32::try_from(bytes.len())?)?;
    ensure!(pointer != 0, "native result allocation failed");
    memory.write(pointer, bytes)?;
    Ok(pointer)
}

/// Where a buffer-size getter's `result<u64, error-code>` holds its value
/// or error code.
const BUFFER_SIZE_OFFSET: usize = 8;

/// Where a keep-alive getter's `result<T, error-code>` holds its value or
/// error code: after the discriminant, at the value's canonical alignment.
fn keep_alive_value_offset(setting: KeepAliveSetting) -> usize {
    match setting {
        KeepAliveSetting::Enabled => 1,
        KeepAliveSetting::IdleTime | KeepAliveSetting::Interval => 8,
        KeepAliveSetting::Count => 4,
    }
}

/// Writes a getter's ok record into `record`, returning its length.
fn write_keep_alive_value(
    record: &mut [u8; 16],
    setting: KeepAliveSetting,
    effective: KeepAlive,
) -> usize {
    let offset = keep_alive_value_offset(setting);
    let mut put = |value: &[u8]| {
        record[offset..offset + value.len()].copy_from_slice(value);
        offset + value.len()
    };
    match setting {
        KeepAliveSetting::Enabled => put(&[u8::from(effective.enabled)]),
        KeepAliveSetting::IdleTime => put(&effective.idle_time.0.to_le_bytes()),
        KeepAliveSetting::Interval => put(&effective.interval.0.to_le_bytes()),
        KeepAliveSetting::Count => put(&effective.count.0.to_le_bytes()),
    }
}
