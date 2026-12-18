//! The export worker owns failures until a flush actually receives them.
use std::{num::NonZeroUsize, sync::mpsc, time::Duration};

use opentelemetry_sdk::{
    error::{OTelSdkError, OTelSdkResult},
    trace::{SpanData, SpanExporter},
};

#[derive(Debug)]
enum Command {
    Batch(Vec<SpanData>),
    Barrier(mpsc::SyncSender<OTelSdkResult>),
}

#[derive(Debug)]
pub(super) struct Acknowledgement(mpsc::Receiver<OTelSdkResult>);

impl Acknowledgement {
    pub(super) fn wait(self, timeout: Duration) -> OTelSdkResult {
        self.0.recv_timeout(timeout).map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => OTelSdkError::Timeout(timeout),
            mpsc::RecvTimeoutError::Disconnected => {
                OTelSdkError::InternalFailure("trace exporter stopped".into())
            }
        })?
    }
}

#[derive(Debug)]
pub(super) struct TraceDelivery {
    commands: mpsc::SyncSender<Command>,
    finished: Acknowledgement,
}

impl TraceDelivery {
    pub(super) fn start(
        exporter: impl SpanExporter + 'static,
        limit: NonZeroUsize,
    ) -> std::io::Result<Self> {
        let (commands, pending) = mpsc::sync_channel(limit.get());
        let (done, finished) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("isoplane-trace-export".into())
            .spawn(move || {
                let result = export_until_closed(exporter, pending);
                if done.send(result).is_err() {
                    tracing::debug!("trace shutdown caller no longer waiting");
                }
            })?;
        Ok(Self {
            commands,
            finished: Acknowledgement(finished),
        })
    }

    pub(super) fn offer(&self, spans: Vec<SpanData>) {
        if self.commands.try_send(Command::Batch(spans)).is_err() {
            tracing::debug!(
                event = "trace_dropped",
                reason = "export_queue_full_or_closed"
            );
        }
    }

    pub(super) fn barrier(&self) -> Result<Acknowledgement, OTelSdkError> {
        // A zero-place rendezvous distinguishes delivery from a caller
        // that timed out between enqueueing the barrier and receiving it.
        let (reply, response) = mpsc::sync_channel(0);
        self.commands
            .try_send(Command::Barrier(reply))
            .map_err(|_| {
                OTelSdkError::InternalFailure("trace export queue full or closed".into())
            })?;
        Ok(Acknowledgement(response))
    }

    pub(super) fn finish(self) -> Acknowledgement {
        drop(self.commands);
        self.finished
    }
}

fn export_until_closed(
    exporter: impl SpanExporter,
    pending: mpsc::Receiver<Command>,
) -> OTelSdkResult {
    let mut interval = Ok(());
    for command in pending {
        match command {
            Command::Batch(spans) => {
                if let Err(error) = futures::executor::block_on(exporter.export(spans)) {
                    tracing::warn!(
                        event = "otlp_trace_export_failed",
                        "complete trace export failed"
                    );
                    interval = interval.and(Err(error));
                }
            }
            Command::Barrier(reply) => {
                interval = match reply.send(interval) {
                    Ok(()) => Ok(()),
                    Err(mpsc::SendError(unreported)) => unreported,
                };
            }
        }
    }
    interval.and(exporter.shutdown())
}
