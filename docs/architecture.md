# How Isoplane runs an application

Use this guide to find the owner of a change. To run an application, start with
the [SDK](../guest-sdks/dotnet/README.md) or the
[deployment guide](userdocs/docs/how-to/deploy-an-application.md).

The Rust host has two entry points. [`isoplane-standalone`](../crates/isoplane-standalone/src/)
builds the Linux `isoplaned` command. [`isoplane-development`](../crates/isoplane-development/src/)
builds the native library that the .NET tools use on Linux, macOS and Windows.
They choose different listeners, capacity policies and lifetimes. They share
the request, preparation and guest execution paths.

## Follow a request

These arrows show calls at runtime. The host supplies the local implementations
when it starts.

```mermaid
flowchart TD
    HTTP[HTTPServer] --> Listener[RequestListener]
    Listener --> Delivery[ResponseDelivery]
    Delivery -->|resolve and dispatch| Router[ApplicationRouter]
    Router -->|RouteLookup| Catalog[LocalApplicationCatalog]
    Delivery -->|admit pinned target| Admission[RequestAdmission]
    Router -->|InvocationDispatcher| Engine[ExecutionEngine]
    Engine --> Check[InvocationAdmission]
    Check -->|accepted start| Queue[SliceScheduler]
    Queue -->|place on pinned generation| Instances[InstanceManager]
    Engine -->|register| Lifecycle[DeploymentLifecycle]
    Lifecycle -->|pin executable| Instances
    Instances -->|ArtifactManager during registration| Store[LocalArtifactStore]
    Queue -->|run one slice| Sandbox[WasmSandbox]
    Sandbox -->|OperationCompletion| Ops[PendingOperations]
    Ops -->|schedule wake| Queue
    Queue -->|settle slice| Finish[InvocationCompletion]
    Finish --> Usage[ExecutionAccounting]
```

1. [Ingress](../crates/isoplane-ingress/src/http_server/) owns the connection,
   request parsing and response delivery. Each request resolves its own target,
   even on a reused connection. A route pin keeps the selected revision alive
   across a queue wait or a deployment. Admission separates the right to do work
   from the capacity needed to deliver the response.
2. [Execution](../crates/isoplane-execution/src/execution_engine/) accepts or
   refuses the invocation. A refusal goes back to ingress. An accepted start has
   one owner through queueing, placement and completion. If another application
   displaces it under load, the scheduler settles it as shed. A matching
   deadline applies to waiting for a start. A resumed request keeps its
   remaining execution budget.
3. Registration has already pinned the verified image for this generation.
   The scheduler reserves a worker turn. The instance manager chooses a resident
   or restores one from that image. Placement never looks up a newer version.
   When a candidate restores for the first time, the scheduler releases the
   worker and retains the original backlog place. The restored store stays
   private until the host confirms selection and the manager rechecks the
   same invocation. Each call into
   [the sandbox](../crates/isoplane-sandbox/src/wasm_sandbox/) requires exclusive
   access to the store. A parked request keeps its request slot and gives up
   the worker. The sandbox returns with an empty guest stack.
4. The host registers asynchronous work before starting it. `PendingOperations`
   tracks the original producer ticket and the current receiver. On handoff to
   `BackgroundWork`, the instance becomes the receiver and the producer can
   finish with its original ticket. Serving completions notify the scheduler,
   which can combine wakes for the same instance. Initialization has a private
   receiver. Only a subsequent turn can enter the guest.
5. `InvocationCompletion` settles each slice and closes the invocation at its
   terminal outcome. `ExecutionAccounting` records usage. Delivery can still
   fail after the HTTP status has been sent. The
   [observer](../crates/isoplane-standalone/src/observation/) keeps the execution
   outcome and the transport result separate.

The portable interfaces live in [`isoplane-contracts`](../crates/isoplane-contracts/src/)
and [`isoplane-providers`](../crates/isoplane-providers/src/). Ingress builds
against these interfaces. It can submit work and report disconnection without
access to a store, the worker queue or the installation.

## From bundle to selected revision

`isoplane bundle` packages the application. [`DeploymentProducer`](../crates/isoplane-standalone/src/deployment/)
validates the command, takes the installation lock and admits the bundle
against the configured runtime inventory. [`DeploymentInstallation`](../crates/isoplane-local/src/catalog/installation.rs)
stages a new revision with immutable application files and settings.

`ApplicationLifecycle` has separate producer and serving implementations.
Only a producer can start initialization. Its `DeploymentLifecycle` joins
requests for the same frozen inputs and `TemplatePreparation` drives sandbox
initialization and capture. If every waiter leaves before publication, the
attempt stops. Once the write begins, the producer waits for its result.
A serving host can verify an existing template and register it.

[`isoplane-runtime-build`](../crates/isoplane-runtime-build/src/)
owns runtime validation and compilation storage. The
[local artifact store](../crates/isoplane-local/src/artifacts/) stages the image
and verifies the published files through the ordinary loader. The catalog binds
the revision to its settings. The candidate receipt identifies that exact
publication.

For a pinned runtime, the optional
[`isoplane-publish-runtime`](../crates/isoplane-standalone/src/bin/publish_runtime.rs)
command uses the server's validated inventory and target profile to run
`RuntimePublication`. The offline command supplies the key and the local
release writer. The server can load that installed runtime after both the key
and the compiler cache have been removed.

The standard server enables `local-build`. Building `isoplane-standalone`
alone without default features leaves `isoplane-runtime-build` out of the
daemon. In that configuration every application needs a
[release pin](userdocs/docs/how-to/deploy-an-application.md#optional-signed-runtime-releases-for-source-builds).
The live control channel carries a receipt and host names. The loader
checks the release under the operator policy it received at startup.
The development host enables its own project cache independently.

| Situation | Who changes the selection |
| --- | --- |
| No daemon owns the installation | The producer commits the verified receipt for the next startup. |
| A daemon owns the installation | The producer submits the receipt over the local control channel. The daemon stages all candidate hosts together and retains the last confirmed routes. |
| The first request restores a candidate | `FirstActivation` coordinates one restore. The route table confirms the matching generation and records the selection before the handler starts. |
| Restore or selection fails before commit | The route table restores the previous host set or removes a new application. Requests pinned to a confirmed generation can finish. |
| A reply is lost after handoff | The command can report an unconfirmed result. Only the installation owner can reconcile it. |
| The daemon restarts | `StartupReconciliation` verifies the selected revisions under the startup guard. The route table publishes the complete set before traffic starts. |

The [catalog](../crates/isoplane-local/src/catalog/) keeps route lookup,
publication, startup inventory and revision access separate. Ingress gets
only a `RouteLookup` that resolves one dispatch right at a time and reports
the route generation for diagnostics. The artifact loader receives a verified grant for
the pinned revision. A later edit to an application's settings takes effect
through a new deployment.

The store schedules [artifact collection](../crates/isoplane-local/src/artifacts/store/collection.rs)
during recovery, after a publication and when the last reader releases a
retired image. A worker can return immediately after releasing its lease.
The store serializes cleanup with selection and checks the artifact identity,
durable references and exclusive lease again before removal. A failed cleanup
can be retried during the next pass.

## Local development and debugging

The [.NET CLI](../tools/Isoplane.Cli/), [test host](../tools/Isoplane.Testing/)
and [VS Code extension](../tools/vscode-isoplane/) use the local toolchain.
[`DevelopmentSession`](../crates/isoplane-development/src/session.rs) holds one
project lock and one loopback listener. It prepares a replacement while the
current revision serves requests. A failed preparation leaves the current app
running. On ordinary replacement the session stops the previous app and starts
the prepared revision on the same port.

[`DebugSession`](../crates/isoplane-development/src/debug.rs) requires a debug
module and a session-owned endpoint. A debug request can park and resume.
Its store is single-use. Debug replacement waits for the active request.
Detaching prepares an ordinary revision and leaves the debugger available if
preparation fails.

## Capacity and shutdown

The standalone host decodes the operator's `[host]` table and keeps the source
line for invalid fields. It translates the settings into execution limits
and supplies `ExecutionCapacity`. Execution holds worker time for one turn,
a request slot from placement through settlement, and memory for the lifetime
of a resident. The standalone memory sampler asks `MemoryReclamation` to release
safe candidates and resamples before deciding whether to pause new starts.
An existing parked request can still resume during a pause.

[`RuntimeAssembly`](../crates/isoplane-standalone/src/runtime_assembly/) owns
listener supervision and shutdown. The scheduler stops accepting new work,
joins workers and settles waiting requests. The host waits for pending artifact
collection and flushes observations before releasing the installation.
The development host also joins
outstanding native callbacks before returning control to the caller.
