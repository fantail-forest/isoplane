//! Lower either packet form into the same typed request and reply.
mod reply;
use super::NativeRequest::{Handle, Socket};
use crate::wasm_sandbox::{network::SocketOperation, resources::HandleRequest};
use anyhow::{bail, ensure, Context, Result};
use isoplane_contracts::guest::native_io::canonical::{
    Action, Definition, KeepAliveSetting, DEFINITIONS, MAX_ARGUMENTS,
};
use isoplane_contracts::guest::native_io::{
    AddressFamily, ByteCount, DurationNanos, KeepAliveChange, ProbeCount, ResourceHandle,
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
    let arguments = ctx.arguments::<MAX_ARGUMENTS>(pointer, count)?;
    call(ctx, definition, &arguments[..count as usize])
}

/// Execute a canonical call synchronously, without suspending the slice.
pub(super) fn call(
    ctx: &mut ImportContext<'_>,
    definition: &Definition,
    arguments: &[u64],
) -> Result<u64> {
    let reply = reply::Reply::check(ctx, definition.action, arguments)?;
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
            let bytes = ctx.bytes(u32::try_from(scalar(1)?)?, length)?;
            Socket(SocketOperation::Resolve {
                network: handle(0)?,
                name: std::str::from_utf8(bytes)?.to_owned(),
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
            let pollables = pollables(ctx, scalar(0)?, scalar(1)?)?;
            let length = usize::try_from(scalar(3)?)?
                .min(isoplane_contracts::guest::imports::MAX_OUT_BUFFER_BYTES);
            let bytes = ctx.bytes(u32::try_from(scalar(2)?)?, length)?.to_vec();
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
        Action::Poll => Handle(HandleRequest::Poll(pollables(ctx, scalar(0)?, scalar(1)?)?)),
        Action::Reject { code, .. } => return reply.reject(ctx, code),
        Action::Trap => bail!("unsupported native operation {}", definition.symbol),
    };
    let super::ImportScope(platform) = ctx.scope()?;
    let result = platform.native_io(request);
    reply.deliver(ctx, result)
}

fn keep_alive_change(setting: KeepAliveSetting, value: u64) -> Result<KeepAliveChange> {
    Ok(match setting {
        KeepAliveSetting::Enabled => KeepAliveChange::Enabled(value != 0),
        KeepAliveSetting::IdleTime => KeepAliveChange::IdleTime(DurationNanos(value)),
        KeepAliveSetting::Interval => KeepAliveChange::Interval(DurationNanos(value)),
        KeepAliveSetting::Count => KeepAliveChange::Count(ProbeCount(u32::try_from(value)?)),
    })
}

fn pollables(ctx: &ImportContext<'_>, pointer: u64, count: u64) -> Result<Vec<ResourceHandle>> {
    let count = usize::try_from(count)?;
    ensure!(
        count <= isoplane_contracts::guest::imports::MAX_OUT_BUFFER_BYTES / 4,
        "native poll list exceeds host buffer limit"
    );
    let pointer = u32::try_from(pointer)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let bytes = ctx.bytes(pointer, count * 4)?;
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| ResourceHandle(u32::from_le_bytes(*word)))
        .collect())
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
