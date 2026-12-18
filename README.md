# Isoplane

Isoplane builds and runs your .NET applications inside WebAssembly sandboxes.
This repository contains the SDK and tools for local development, testing and
debugging, plus the Isoplane engine, which runs your applications on a single
machine. The engine is Rust; the SDK is C#.

[How Isoplane runs an application](docs/architecture.md) follows a request,
a deployment and a local reload through the host. The
[engineering handbook](AGENTS.md) covers tooling, code review and the four
invariants that guide the design. [Customer guides](docs/userdocs/) cover
local development, testing, debugging and
[self-hosted deployment](docs/userdocs/docs/how-to/deploy-an-application.md).
One engine serves multiple applications by their configured Host names.

## Design target

Isoplane is designed for extremely dense, oversubscribed deployments, with
response latencies as good as, if not better than, all other current .NET
hosting options that offer scale-to-zero. The initial engineering target is
1,000 instances running typical .NET API workloads on a single 16-core host
machine with 64 GiB of system memory.

The target explains the decisions that set Isoplane apart from other ways of
running .NET:

- **Every instance starts from a memory template.** The engine runs an
  application's startup code once, saves the application's memory, and starts
  each instance as a copy-on-write clone of that memory. A new instance skips
  startup work, and instances share the parts of the template they never
  modify.
- **Instances share a small pool of threads.** An instance occupies a thread
  only while its code is running. When the code awaits, the thread is free to
  run another instance, and the engine performs the I/O on a separate pool.
- **Nothing blocks.** A synchronous wait would occupy a thread without doing
  any work, so the .NET runtime throws instead of blocking, and applications
  await their I/O.

[How .NET differs on Isoplane](docs/userdocs/docs/concepts/dotnet-runtime-differences.md)
describes what these decisions mean for application code.

Please understand that we use this target as a north star to inform our
engineering decisions, and that it's not intended as a performance guarantee.
Isoplane's performance in your environment will depend heavily on your hardware
and workload.

## Using Isoplane

The [Quickstart](https://isoplane.dev/docs/quickstart) walks through installing
the `Isoplane.Cli` .NET tool, setting up the SDK and running your first application.
The [documentation](https://isoplane.dev/docs/) includes tutorials, how-to guides
and API references. SDK packages are published as `Isoplane.*` on NuGet.

## Support and feedback

- [Report a bug](https://github.com/fantail-forest/isoplane/issues/new?template=bug_report.yml)
  in the SDK, CLI, templates or self-hosted daemon. Include your version, operating
  system and reproduction steps.
- [Request a feature](https://github.com/fantail-forest/isoplane/issues/new?template=feature_request.yml).
- [Ask a question or share what you built](https://github.com/fantail-forest/isoplane/discussions).
- [Report a security issue privately](SECURITY.md).

## Building and testing

Task prepares build dependencies and test fixtures; Cargo and MSBuild compile them.
Install Task, rustup 1.28 or later, Python 3.11 or later, your platform's C compiler,
Node.js 26 and Corepack. Node.js 26 is the current LTS release and does not include
Corepack; install it with `npm install --global corepack`.
On Windows, install MSYS2 at `C:\msys64` and the Visual Studio C++ Build Tools
with x64/x86 tools, ATL, CMake and the C++ redistributable. The exact Visual
Studio component IDs are in [windows-build-components.json](scripts/windows-build-components.json).

From the repository root, run

```sh
task setup
task --list
task build
task test -- -- --skip a_prepared_release_
```

Setup installs the pinned .NET SDK and guest tools. Running any Task target uses
Corepack to register the repository's Git hooks. Platform runtime builds run
on Linux; customer applications compile to IL packages for that shared runtime.
`rust-toolchain.toml` selects the Rust toolchain, `global.json` the
contributor .NET SDK and `.node-version` the Node.js release. [tools.env](tools.env) pins the other development tools,
and [guest-runtime/manifest.env](guest-runtime/manifest.env) the wasi-sdk
release. The `MINIMUM_DOTNET_SDK_VERSION` pin in `tools.env` selects the oldest
supported customer SDK for the Linux Hot Reload and release installation checks.

Task prepares guest modules before starting tests. Fixture helpers load those
artifacts and fail with the preparation command if an input is missing. The
installation journey additionally requires an explicitly prepared release.

## Continuous integration

[CI](.github/workflows/ci.yml) checks pushes to `main` and pull-request updates.
[Path filters](.github/changes.yml) select affected build components, including
shared inputs and generated-reference dependencies. Rust checks include library
tests, hostile guests and sandbox enforcement. Native SDK support is
built and checked on Linux, Windows x64 and macOS ARM64. `isoplaned` is built
for Linux only, because it maps prepared templates with memory-management
facilities the engine has only there. Managed SDK tests, docs
builds and extension unit tests/packaging run in separate jobs when affected.
The workflow aggregates its results in **CI passed**.

A change to the engine, the SDK, the runtime build or a pinned dependency also
runs the host suite, which is the Rust test suite with .NET guests running in
the sandbox. On Windows and macOS it runs the shared runtime's acceptance tests
against the runtime modules and application archives built on Linux. A change
to the SDK, its tools, the runtime build, a pinned
dependency or the scenario tests adds the SDK suite of managed, installed-tool,
debugging, VS Code and PostgreSQL journeys.

[Nightly](.github/workflows/nightly.yml) runs at 03:23 UTC. It compares inputs
against the last successful nightly run, retrying failed changes and skipping
unchanged inputs. Manual dispatch forces a run. It runs the Linux host and SDK suites
and the Windows and macOS runtime acceptance tests.

Nightly also runs the [release build](.github/workflows/release-build.yml).
The `release-build / linux-x64` job runs both installation journeys against the
staged Linux packages and tests the packaged daemon across a service restart.
The editor job builds the VSIX. Windows and macOS pack
their releases from the shared Linux packages, and each then installs its release
and builds an application with it. A last job packs one feed holding all three
native libraries. It verifies byte-for-byte copies of the shared packages and checks that
the CLI and native packages contain the combined platform payloads. The jobs
exchange their outputs as workflow artifacts.

[Release](.github/workflows/release.yml) runs by manual dispatch. It runs the same suites
and build, signing the Windows and macOS native libraries. When dispatched from
`main` with `publish` set, publication waits for the release build and the host,
cross-platform runtime, and SDK suites to pass. It publishes the NuGet packages
and VSIX, then tags the commit and uploads the Linux daemon archive.

A pull request can pin a fork commit that has not landed. The .NET runtime and
OpenSSL forks build every push to `isoplane-revisions` or an `isoplane/**`
branch and keep the result as a workflow artifact for 90 days. The runtime
fork's build consumes the OpenSSL build for its pinned revision and produces a
portable compiler feed. Isoplane downloads the feed for its committed runtime
submodule revision, waiting for a fork build that is still running, and checks
the feed's OpenSSL, ICU and WASI SDK identities. A fork revision can also have
a release, which keeps its build with no expiry. A download uses the release
when the revision has one and the workflow artifact otherwise.

The debugger builds on a fork of Mono's `debugger-libs`, pinned by the
`tools/debugger-libs` submodule. The managed build compiles it from source, so
that fork has no build or release of its own.

The `fork-pins` commit status on a pull request stays pending until every
pinned fork commit is on its fork's `isoplane-revisions` branch, and its
description names the forks whose pins are not. The suites run against unlanded
commits meanwhile, and **CI passed** does not wait for the pins. A pull request
from a fork of Isoplane cannot post the status, so there, as on pushes and
manual runs, the **Fork pin status** job fails instead while a pin has not
landed. A fork pull request is squash merged, which gives its change a new
commit on `isoplane-revisions`. The fork then notifies Isoplane.
[Move fork pins](.github/workflows/move-fork-pins.yml) runs
`scripts/move-fork-pins` on every open Isoplane pull request. It commits a move
to the new commit wherever a pin is the head commit of a merged fork pull
request. A pin that the pull request moved onto `isoplane-revisions` then
follows that branch's head as later fork changes land, so the pull request can
be carried onto a fork commit that needs Isoplane changes it lacks; its checks
show that. A pin the pull request did not move stays. An OpenSSL move also needs the runtime fork to record the new commit
as its `OPENSSL_REVISION`, which the script reports and does not do.

In a stack of pull requests, only the pull request that changed a pin gets
the move. Those above it take the pin from their base branch, and the run
linked from their `fork-pins` status says that the pin comes from the base.
They pick up the move when the stack is rebased, with `gh stack rebase` and
`gh stack push`, or by GitHub after the pull request below merges. A rebase
replaces each commit, so the original signatures do not carry over.
`gh stack rebase` signs the new commits as the Git configuration of whoever
runs it says. With signing off they are unsigned, and with it on they carry
that contributor's key, also on another author's commits. GitHub's
**Rebase stack** button also works, but the commits it creates are not signed
with their author's key.

Publication needs more than a workflow artifact. `task release:publication`
fails unless the pinned runtime and OpenSSL fork commits each have a release
holding their build outputs. Each fork's **Isoplane build release** workflow
creates that release from the build of a landed commit.

Portable runtime modules include Isoplane SDK sources and have an exact-input
cache. Jobs exchange compressed artifacts. Wasmtime builds through Cargo with
the consuming project's features and toolchain; Rust dependency caches are
separate per platform. Native preparations remain local to each job.

Local builds can download the same compiler feed with `task runtime:fetch`, then
select it with `ISOPLANE_TEST_RUNTIME_FEED="$PWD/.build/wasm32/runtime/feed" task build`.
A feed that comes from a workflow artifact needs a signed-in GitHub CLI.
`task runtime:compiler` builds from the checked-out fork sources on Linux using
the same packaging recipe as the runtime fork's CI.

The workflows use standard hosted runners. They bound compilation parallelism,
omit Rust test debug information and report disk consumption; fitting a cold full
build into GitHub's available disk still requires a hosted run. `act` can exercise
Linux jobs locally, but does not emulate macOS/Windows, GitHub permissions, job
timeouts or the hosted disk allowance. Permission-sensitive tests also need a
container without root permission-bypass capabilities. The heavy workflows need
working Docker access for their integration tests. To check workflow syntax locally without fetching the source forks:

```sh
act workflow_dispatch -W .github/workflows/ci.yml -j tooling \
  -P ubuntu-24.04=catthehacker/ubuntu:act-24.04 --rm
```

## Layout

Each Rust crate describes its responsibility in its manifest. To list the
crates and their descriptions, run

```sh
cargo metadata --no-deps --format-version 1 \
  | jq -r '.packages[] | "\(.name): \(.description)"'
```

| Path                  | What it is                                                                |
| --------------------- | ------------------------------------------------------------------------- |
| `crates/`              | [Rust host components](docs/architecture.md), the `isoplaned` command, the development library and their test support. |
| `guest-sdks/dotnet`    | The C# guest SDK. |
| `guest-sdks/rust`      | Internal Rust helpers for guest test fixtures. |
| `guests/`             | The guest modules: fixtures the engine's tests drive.                     |
| `docs/userdocs` | Customer guides for Isoplane. |
| `docs/opinion-registry` | How software is built here.                                             |
| `scripts/`            | Fork pin management, release packaging and installation checks. |

## License

First-party code is available under the [Apache License 2.0](LICENSE.txt).
Third-party dependencies and forks retain their original licenses and notices.
