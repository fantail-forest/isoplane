use super::NativeRequest::{Handle, Socket};
use crate::wasm_sandbox::{network::SocketOperation, resources::HandleRequest};
use anyhow::{bail, ensure, Context, Result};
use isoplane_contracts::guest::native_io::canonical::{
    Action, Definition, KeepAliveSetting, DEFINITIONS, MAX_ARGUMENTS,
};
use isoplane_contracts::guest::native_io::{
    AddressFamily, ByteCount, DurationNanos, Error, KeepAlive, KeepAliveChange, ProbeCount,
    ResourceHandle, Response,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};

use crate::wasm_sandbox::abi::{AbiFault, ImportContext, Memory};

/// Decode a bounded packet and enforce the capability declared by its caller.
pub(super) fn packet(
    ctx: &mut ImportContext<'_>,
    capability: isoplane_contracts::guest::imports::HostImport,
    operation: u32,
    pointer: u32,
    count: u32,
) -> Result<u64> {
    let definition = DEFINITIONS
        .iter()
        .find(|definition| definition.id.0 == operation)
        .ok_or(AbiFault::InvalidStatus("unknown native I/O operation"))?;
    if definition.service != capability {
        return Err(AbiFault::Capability {
            import: definition.capability,
        }
        .into());
    }
    if count as usize != definition.sig.params.len() {
        return Err(AbiFault::InvalidStatus(
            "native I/O argument count differs from its canonical signature",
        )
        .into());
    }
    ctx.check(pointer, count as usize * 8)?;
    let mut arguments = [0; MAX_ARGUMENTS];
    for (index, argument) in arguments.iter_mut().take(count as usize).enumerate() {
        let address = pointer
            .checked_add((index * 8) as u32)
            .context("native I/O packet address overflow")?;
        let mut bytes = [0; 8];
        ctx.read(address, &mut bytes)?;
        *argument = u64::from_le_bytes(bytes);
    }
    call(ctx, definition, &arguments[..count as usize])
}

/// The complete canonical return area is part of the request. Validate the
/// larger of success and error before a resource is created, read or changed.
fn result_size(action: Action) -> Option<usize> {
    Some(match action {
        Action::KeepAlive(setting) => 2 * keep_alive_value_offset(setting),
        Action::BufferSize(_) => 16,
        Action::SetKeepAlive(_)
        | Action::SetBufferSize(_)
        | Action::Connect
        | Action::Shutdown
        | Action::ErrorCode => 2,
        Action::CreateTcp | Action::Resolve | Action::ErrorMessage | Action::Poll => 8,
        Action::FinishConnect | Action::Read => 12,
        Action::NextAddress => 22,
        Action::SocketAddress { .. } => 36,
        Action::Reject { error_offset, .. } => error_offset + 1,
        Action::NoDelay
        | Action::Network
        | Action::TrySendWithErrorCode
        | Action::Subscribe
        | Action::Timer { .. }
        | Action::Ready
        | Action::Drop(_)
        | Action::Trap => return None,
    })
}

/// Execute a canonical call synchronously, without suspending the slice.
pub(super) fn call(
    ctx: &mut ImportContext<'_>,
    definition: &Definition,
    arguments: &[u64],
) -> Result<u64> {
    if let Some(length) = result_size(definition.action) {
        ctx.check(return_pointer(arguments)?, length)?;
    }
    let scalar = |index: usize| {
        arguments
            .get(index)
            .copied()
            .context("native I/O argument missing")
    };
    let handle = |index| scalar(index).and_then(|value| Ok(ResourceHandle(u32::try_from(value)?)));
    let request = match definition.action {
        Action::NoDelay => Socket(SocketOperation::NoDelay {
            socket: handle(0)?,
            enabled: match scalar(1)? {
                0 => Some(false),
                1 => Some(true),
                value if value == u64::from(u32::MAX) => None,
                _ => bail!("invalid TCP_NODELAY setting"),
            },
        }),
        Action::KeepAlive(_) => Socket(SocketOperation::KeepAlive {
            socket: handle(0)?,
            change: None,
        }),
        Action::SetKeepAlive(setting) => Socket(SocketOperation::KeepAlive {
            socket: handle(0)?,
            change: Some(keep_alive_change(setting, scalar(1)?)?),
        }),
        Action::BufferSize(buffer) => Socket(SocketOperation::BufferSize {
            socket: handle(0)?,
            buffer,
            requested: None,
        }),
        Action::SetBufferSize(buffer) => Socket(SocketOperation::BufferSize {
            socket: handle(0)?,
            buffer,
            requested: Some(ByteCount(scalar(1)?)),
        }),
        Action::Network => Handle(HandleRequest::Network),
        Action::Resolve => {
            let length = usize::try_from(scalar(2)?)?;
            ensure!(
                length <= isoplane_contracts::guest::imports::MAX_OUT_BUFFER_BYTES,
                "native DNS name exceeds host buffer limit"
            );
            let mut bytes = vec![0; length];
            ctx.read(u32::try_from(scalar(1)?)?, &mut bytes)?;
            Socket(SocketOperation::Resolve {
                network: handle(0)?,
                name: String::from_utf8(bytes)?,
            })
        }
        Action::NextAddress => Socket(SocketOperation::NextAddress(handle(0)?)),
        Action::SocketAddress { peer } => Socket(SocketOperation::SocketAddress {
            socket: handle(0)?,
            peer,
        }),
        Action::Shutdown => Socket(SocketOperation::Shutdown {
            socket: handle(0)?,
            how: match scalar(1)? {
                0 => std::net::Shutdown::Read,
                1 => std::net::Shutdown::Write,
                2 => std::net::Shutdown::Both,
                _ => bail!("invalid canonical socket shutdown direction"),
            },
        }),
        Action::CreateTcp => Socket(SocketOperation::CreateTcp(match scalar(0)? {
            0 => AddressFamily::V4,
            1 => AddressFamily::V6,
            _ => bail!("invalid socket address family"),
        })),
        Action::Connect => Socket(SocketOperation::Connect {
            socket: handle(0)?,
            network: handle(1)?,
            destination: destination(arguments)?,
        }),
        Action::FinishConnect => Socket(SocketOperation::FinishConnect(handle(0)?)),
        Action::Read => Socket(SocketOperation::Read {
            stream: handle(0)?,
            length: ByteCount(scalar(1)?),
        }),
        Action::ErrorMessage => Handle(HandleRequest::ErrorMessage(handle(0)?)),
        Action::ErrorCode => Handle(HandleRequest::ErrorCode(handle(0)?)),
        Action::TrySendWithErrorCode => {
            let count = usize::try_from(scalar(1)?)?;
            ensure!(
                count <= isoplane_contracts::guest::imports::MAX_OUT_BUFFER_BYTES / 4,
                "native send pollables exceed host buffer limit"
            );
            let pointer = u32::try_from(scalar(0)?)?;
            let mut pollables = Vec::with_capacity(count);
            for index in 0..count {
                let address = pointer
                    .checked_add((index * 4) as u32)
                    .context("native send pollable address overflow")?;
                let mut bytes = [0; 4];
                ctx.read(address, &mut bytes)?;
                pollables.push(ResourceHandle(u32::from_le_bytes(bytes)));
            }
            let length = usize::try_from(scalar(3)?)?
                .min(isoplane_contracts::guest::imports::MAX_OUT_BUFFER_BYTES);
            let mut bytes = vec![0; length];
            ctx.read(u32::try_from(scalar(2)?)?, &mut bytes)?;
            Socket(SocketOperation::TrySend { pollables, bytes })
        }
        Action::Subscribe => Handle(HandleRequest::Subscribe(handle(0)?)),
        Action::Timer { absolute } => {
            let nanos = scalar(0)?;
            let duration = if absolute {
                nanos.saturating_sub(ctx.clock_ms().saturating_mul(1_000_000))
            } else {
                nanos
            };
            Handle(HandleRequest::Timer(DurationNanos(duration)))
        }
        Action::Ready => Handle(HandleRequest::Ready(handle(0)?)),
        Action::Drop(kind) => Handle(HandleRequest::Drop {
            handle: handle(0)?,
            kind,
        }),
        Action::Poll => {
            let count = usize::try_from(scalar(1)?)?;
            ensure!(
                count <= isoplane_contracts::guest::imports::MAX_OUT_BUFFER_BYTES / 4,
                "native poll list exceeds host buffer limit"
            );
            let pointer = u32::try_from(scalar(0)?)?;
            let mut handles = Vec::with_capacity(count);
            for index in 0..count {
                let address = pointer
                    .checked_add((index * 4) as u32)
                    .context("native poll address overflow")?;
                let mut bytes = [0; 4];
                ctx.read(address, &mut bytes)?;
                handles.push(ResourceHandle(u32::from_le_bytes(bytes)));
            }
            Handle(HandleRequest::Poll(handles))
        }
        Action::Reject { error_offset, code } => {
            write_error(ctx, arguments, error_offset, code)?;
            return Ok(0);
        }
        Action::Trap => bail!("unsupported native operation {}", definition.symbol),
    };
    let result = ctx.platform()?.native_io(request);
    match result {
        Ok(Response::NoDelay(enabled)) => Ok(u64::from(enabled)),
        Ok(Response::KeepAlive(effective)) => {
            // A setter's `result<_, error-code>` is the ok discriminant and
            // its padding; a getter's carries the value it read.
            let mut record = [0; 16];
            let length = if let Action::KeepAlive(setting) = definition.action {
                write_keep_alive_value(&mut record, setting, effective)
            } else {
                2
            };
            ctx.write(return_pointer(arguments)?, &record[..length])?;
            Ok(0)
        }
        Ok(Response::BufferSize(size)) => {
            // As for keep-alive: a setter's record is the ok discriminant and
            // its padding; a getter's carries the size at its u64 alignment.
            let mut record = [0; 16];
            let length = if matches!(definition.action, Action::BufferSize(_)) {
                record[BUFFER_SIZE_OFFSET..].copy_from_slice(&size.0.to_le_bytes());
                record.len()
            } else {
                2
            };
            ctx.write(return_pointer(arguments)?, &record[..length])?;
            Ok(0)
        }
        Ok(Response::Done) => {
            if matches!(definition.action, Action::Connect | Action::Shutdown) {
                ctx.write(return_pointer(arguments)?, &[0, 0])?;
            }
            Ok(0)
        }
        Ok(Response::Handle(handle)) => {
            if matches!(definition.action, Action::CreateTcp | Action::Resolve) {
                let mut bytes = [0; 8];
                bytes[4..].copy_from_slice(&handle.0.to_le_bytes());
                ctx.write(return_pointer(arguments)?, &bytes)?;
                Ok(0)
            } else {
                Ok(u64::from(handle.0))
            }
        }
        Ok(Response::Streams { input, output }) => {
            let mut bytes = [0; 12];
            bytes[4..8].copy_from_slice(&input.0.to_le_bytes());
            bytes[8..12].copy_from_slice(&output.0.to_le_bytes());
            ctx.write(return_pointer(arguments)?, &bytes)?;
            Ok(0)
        }
        Ok(Response::Ready(ready)) => Ok(u64::from(ready)),
        Ok(Response::SocketAddress(address)) => {
            let mut record = [0; 36];
            record[8..10].copy_from_slice(&address.port().to_le_bytes());
            match address {
                SocketAddr::V4(address) => record[10..14].copy_from_slice(&address.ip().octets()),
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
            ctx.write(return_pointer(arguments)?, &record)?;
            Ok(0)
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
            ctx.write(return_pointer(arguments)?, &record)?;
            Ok(0)
        }
        Ok(Response::Bytes(bytes)) => {
            let pointer = if bytes.is_empty() {
                0
            } else {
                let pointer = ctx.allocate(u32::try_from(bytes.len())?)?;
                ensure!(pointer != 0, "native stream result allocation failed");
                ctx.write(pointer, &bytes)?;
                pointer
            };
            let mut record = [0; 12];
            let offset = if matches!(definition.action, Action::ErrorMessage) {
                0
            } else {
                4
            };
            record[offset..offset + 4].copy_from_slice(&pointer.to_le_bytes());
            record[offset + 4..offset + 8]
                .copy_from_slice(&u32::try_from(bytes.len())?.to_le_bytes());
            ctx.write(return_pointer(arguments)?, &record[..offset + 8])?;
            Ok(0)
        }
        Ok(Response::Capacity(capacity)) => Ok(capacity.0),
        Ok(Response::Closed) => {
            // stream-error::closed, after the discriminant word.
            let mut record = [0; 12];
            record[0] = 1;
            record[4] = 1;
            ctx.write(return_pointer(arguments)?, &record)?;
            Ok(0)
        }
        Ok(Response::ErrorCode(code)) => {
            // option<error-code>: the discriminant, then the code.
            ctx.write(return_pointer(arguments)?, &[1, code as u8])?;
            Ok(0)
        }
        Ok(Response::StreamError(handle)) => {
            // stream-error::last-operation-failed, the error handle after
            // its discriminant.
            let mut record = [0; 12];
            record[0] = 1;
            record[8..].copy_from_slice(&handle.0.to_le_bytes());
            ctx.write(return_pointer(arguments)?, &record)?;
            Ok(0)
        }
        Ok(Response::ReadyIndexes(indexes)) => {
            let bytes: Vec<_> = indexes
                .iter()
                .flat_map(|index| index.to_le_bytes())
                .collect();
            let pointer = ctx.allocate(u32::try_from(bytes.len())?)?;
            ensure!(pointer != 0, "native poll result allocation failed");
            ctx.write(pointer, &bytes)?;
            let mut record = [0; 8];
            record[..4].copy_from_slice(&pointer.to_le_bytes());
            record[4..].copy_from_slice(&u32::try_from(indexes.len())?.to_le_bytes());
            ctx.write(return_pointer(arguments)?, &record)?;
            Ok(0)
        }
        Err(error) => {
            if matches!(definition.action, Action::NoDelay) {
                return Ok(u64::MAX);
            }
            if matches!(definition.action, Action::TrySendWithErrorCode) {
                return Ok(if matches!(error, Error::WouldBlock) {
                    isoplane_contracts::guest::native_io::canonical::SEND_PENDING
                } else {
                    isoplane_contracts::guest::native_io::canonical::send_failure(
                        error.network_error_code(),
                    )
                });
            }
            let offset = match definition.action {
                Action::CreateTcp
                | Action::FinishConnect
                | Action::Resolve
                | Action::SocketAddress { .. } => 4,
                Action::NextAddress => 2,
                Action::Connect
                | Action::Shutdown
                | Action::SetKeepAlive(_)
                | Action::SetBufferSize(_) => 1,
                Action::KeepAlive(setting) => keep_alive_value_offset(setting),
                Action::BufferSize(_) => BUFFER_SIZE_OFFSET,
                Action::Network
                | Action::NoDelay
                | Action::Subscribe
                | Action::Read
                | Action::TrySendWithErrorCode
                | Action::ErrorMessage
                | Action::ErrorCode
                | Action::Timer { .. }
                | Action::Poll
                | Action::Ready
                | Action::Drop(_)
                | Action::Reject { .. }
                | Action::Trap => return Err(error.into()),
            };
            let code = error.network_error_code();
            write_error(ctx, arguments, offset, code as u8)?;
            Ok(0)
        }
    }
}

/// Where a buffer-size getter's `result<u64, error-code>` holds its value
/// or error code.
const BUFFER_SIZE_OFFSET: usize = 8;

fn keep_alive_change(setting: KeepAliveSetting, value: u64) -> Result<KeepAliveChange> {
    Ok(match setting {
        KeepAliveSetting::Enabled => KeepAliveChange::Enabled(value != 0),
        KeepAliveSetting::IdleTime => KeepAliveChange::IdleTime(DurationNanos(value)),
        KeepAliveSetting::Interval => KeepAliveChange::Interval(DurationNanos(value)),
        KeepAliveSetting::Count => KeepAliveChange::Count(ProbeCount(u32::try_from(value)?)),
    })
}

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

fn return_pointer(arguments: &[u64]) -> Result<u32> {
    let raw = arguments
        .last()
        .ok_or(AbiFault::InvalidStatus("native result pointer missing"))?;
    u32::try_from(*raw)
        .map_err(|_| AbiFault::InvalidMemory("native result address overflow").into())
}

fn write_error(memory: &mut impl Memory, arguments: &[u64], offset: usize, code: u8) -> Result<()> {
    let mut bytes = [0; 16];
    bytes[0] = 1;
    bytes[offset] = code;
    memory.write(return_pointer(arguments)?, &bytes[..=offset])
}

fn destination(arguments: &[u64]) -> Result<SocketAddr> {
    let port = u16::try_from(arguments[3])?;
    match arguments[2] {
        0 => Ok(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(
                u8::try_from(arguments[4])?,
                u8::try_from(arguments[5])?,
                u8::try_from(arguments[6])?,
                u8::try_from(arguments[7])?,
            )),
            port,
        )),
        1 => {
            let mut segments = [0; 8];
            for (segment, value) in segments.iter_mut().zip(&arguments[5..13]) {
                *segment = u16::try_from(*value)?;
            }
            Ok(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(segments),
                port,
                u32::try_from(arguments[4])?,
                u32::try_from(arguments[13])?,
            )))
        }
        _ => bail!("invalid canonical socket address family"),
    }
}
