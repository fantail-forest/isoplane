//! Console filtering and independent collector pipelines. The local observer
//! closes both providers on its worker after it seals the event stream.
use super::{diagnostics, export, OtlpEndpoint, TelemetryError, TraceLimits};

use opentelemetry::trace::TracerProvider as _;
use std::sync::Arc;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;

pub(super) type ExportErrors = Arc<[opentelemetry_sdk::error::OTelSdkError]>;

/// Owns shutdown of the optional batch exporters.
pub struct OperatorOutput {
    provider: Option<opentelemetry_sdk::logs::SdkLoggerProvider>,
    trace_provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
    trace_timeout: std::time::Duration,
}

impl OperatorOutput {
    /// Flushes queued events and stops the exporter. Call outside an async reactor.
    pub fn shutdown(self) -> Result<(), TelemetryError> {
        self.finish().map_err(TelemetryError::Shutdown)
    }

    pub(super) fn finish(self) -> Result<(), ExportErrors> {
        let mut errors = Vec::new();
        if let Some(provider) = self.provider {
            // Force-flush preserves export errors; batch shutdown only acknowledges worker exit.
            errors.extend(
                [provider.force_flush(), provider.shutdown()]
                    .into_iter()
                    .filter_map(Result::err),
            );
        }
        if let Some(provider) = self.trace_provider {
            // Closing the trace processor drains every admitted batch and
            // reports prior failures. An extra flush barrier would compete
            // with the last complete trace for a bounded queue place.
            if let Err(error) = provider.shutdown_with_timeout(self.trace_timeout) {
                errors.push(error);
            }
        }
        if !errors.is_empty() {
            return Err(errors.into());
        }
        Ok(())
    }
}

/// Installs diagnostic output through `writer` and optional OTLP exporters, with
/// operator-supplied bounds on complete-trace buffering.
/// Construction uses a blocking HTTP client; call outside an async reactor.
pub fn init_with_limits<W>(
    json: bool,
    writer: W,
    node: &str,
    endpoint: Option<&OtlpEndpoint>,
    traces_endpoint: Option<&OtlpEndpoint>,
    limits: TraceLimits,
) -> Result<OperatorOutput, TelemetryError>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(
            "info,isoplane_standalone=debug,isoplaned=debug,isoplane_ingress=debug",
        )
    });
    let (logging, subscriber) = build_with_limits(
        json,
        writer,
        node,
        endpoint,
        traces_endpoint,
        filter,
        limits,
    )?;
    if let Err(error) = tracing::dispatcher::set_global_default(subscriber) {
        if let Err(cleanup) = logging.shutdown() {
            eprintln!("telemetry setup cleanup failed: {cleanup}");
        }
        return Err(error.into());
    }
    Ok(logging)
}

fn build_with_limits<W>(
    json: bool,
    writer: W,
    node: &str,
    endpoint: Option<&OtlpEndpoint>,
    traces_endpoint: Option<&OtlpEndpoint>,
    filter: tracing_subscriber::EnvFilter,
    limits: TraceLimits,
) -> Result<(OperatorOutput, tracing::Dispatch), TelemetryError>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    let safe = tracing_subscriber::filter::filter_fn(diagnostics::contains_no_collector_payload);
    let text = if json {
        tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(true)
            .with_writer(writer)
            .with_filter(safe)
            .with_filter(filter)
            .boxed()
    } else {
        tracing_subscriber::fmt::layer()
            .with_writer(writer)
            .with_filter(safe)
            .with_filter(filter)
            .boxed()
    };
    let resource = export::resource(node);
    let provider = endpoint
        .map(|endpoint| export::provider(resource.clone(), endpoint))
        .transpose()?;
    let events = provider.as_ref().map(|provider| {
        opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(provider)
            .with_filter(
                tracing_subscriber::filter::Targets::new()
                    .with_target(
                        isoplane_contracts::observation::COMPLETION_TARGET,
                        tracing::Level::INFO,
                    )
                    .with_target(
                        isoplane_contracts::observation::TRANSITION_TARGET,
                        tracing::Level::INFO,
                    ),
            )
    });
    let trace_provider = match traces_endpoint
        .map(|endpoint| export::trace_provider(resource, endpoint, limits))
        .transpose()
    {
        Ok(provider) => provider,
        Err(error) => {
            if let Some(logs) = provider {
                if logs.shutdown().is_err() {
                    eprintln!("telemetry startup cleanup failed");
                }
            }
            return Err(error);
        }
    };
    let traces = trace_provider.as_ref().map(|provider| {
        tracing_opentelemetry::layer()
            .with_tracer(provider.tracer("isoplaned"))
            .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                metadata.is_span() && metadata.target().starts_with("isoplane")
            }))
    });
    let subscriber = tracing::Dispatch::new(
        tracing_subscriber::registry()
            .with(text)
            .with(events)
            .with(traces)
            .with(diagnostics::CollectorDiagnostics.with_filter(
                tracing_subscriber::filter::filter_fn(|metadata| {
                    !diagnostics::contains_no_collector_payload(metadata)
                }),
            )),
    );
    Ok((
        OperatorOutput {
            provider,
            trace_provider,
            trace_timeout: limits.flush_timeout(),
        },
        subscriber,
    ))
}

#[cfg(test)]
pub(super) fn build<W>(
    json: bool,
    writer: W,
    node: &str,
    endpoint: Option<&OtlpEndpoint>,
    traces_endpoint: Option<&OtlpEndpoint>,
    filter: tracing_subscriber::EnvFilter,
) -> Result<(OperatorOutput, tracing::Dispatch), TelemetryError>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    build_with_limits(
        json,
        writer,
        node,
        endpoint,
        traces_endpoint,
        filter,
        TraceLimits::default(),
    )
}
