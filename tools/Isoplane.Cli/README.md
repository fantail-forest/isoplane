# Isoplane CLI

The package includes the managed CLI and `isoplane-development` support library.
Native code validates modules and runs local dev/debug sessions through the host;
project discovery, builds, watching and output are managed.
Application builds use the .NET SDK and restore the shared WASM runtime from NuGet.
The local host commands require the separately installed `isoplaned` executable on PATH.

The .NET tool owns publication and source watching; its bundled native runtime
validates, prepares and executes WASM. Release builds share Linux-built managed assemblies and attach native support
for Linux x64, Windows x64 and macOS ARM64.

From the repository root, use `task cli` to stage a development CLI and
`task release` to assemble platform packages.

Every first-party package packs as the release version `Directory.Build.props`
declares. `isoplane --version` reports the installed CLI version and its source
revision.

The tool requires .NET 10. `isoplane setup` checks native prerequisites and
installs the matching `Isoplane.Templates` package through NuGet. Project restores
supply the SDK targets and shared runtime. No Isoplane workload or MSI is required.
Windows requires the Microsoft Visual C++ x64 Redistributable. On Ubuntu, setup
can install missing native prerequisites after confirmation or with `--yes`.

For an explicit `--source DIRECTORY|URL`, setup verifies `release.json` and its
package checksums, copies the packages into `ISOPLANE_HOME/packages` (default
`~/.isoplane/packages`), and registers that local NuGet feed. Setup records ownership
in `installation.json`. `isoplane uninstall-sdk` removes owned templates and
optional feed resources, keeping the CLI. `isoplane doctor` checks the SDK,
bundled native library and templates, and reports whether the debugger's
library is installed.

`task release` assembles NuGet packages with dependency notices. No Rust compiler,
WASI compiler or host Mono is required to build managed application packages.
Run a generated app with `dotnet run` or `isoplane dev --project /path/to/app`.
The application package, session state and staging files live under the
project's `.isoplane/` directory, and what a session prepares from the project
under its MSBuild intermediate output directory. `ISOPLANE_TARGET_DIR`
moves all of that to a per-project folder under the directory it names. The
compiled shared runtime is kept once per user: in `ISOPLANE_CACHE_DIR/runtimes`
when that is set, else `ISOPLANE_HOME/cache/runtimes` when `ISOPLANE_HOME` is
set, and otherwise in the platform's cache directory (`~/.cache/isoplane`,
`~/Library/Caches/isoplane` or `%LOCALAPPDATA%\Isoplane\Cache`).
`isoplane cache info` reports it and `isoplane cache clean` empties it;
`isoplane prepare-runtime --runtime DIRECTORY` fills it ahead of the first session. Set
`SOURCE_DATE_EPOCH` to date every file in an application package with that time,
so that the same source builds the same package on any machine. Standard NuGet
and SourceLink caches remain shared.
The session's port, settings and limit overrides come from the project's launch
profile and User Secrets. Source edits rebuild the application package and replace
it after a successful build; failed builds leave the last working app serving. Ctrl+C stops the session and its
active child processes.

Normal development output shows compact application logs and keeps runtime
internals hidden. For process-owning test tools, `dev --json` writes JSON
ready/reloaded records with the actual bound `url`; structured runtime
diagnostics go to stderr. `RUST_LOG=debug` increases their detail. `--port 0`
requests an available port. Opt-in `--shutdown-on-stdin-close` ends the session
when its caller closes stdin; interactive sessions retain normal Ctrl+C behavior.

`isoplane bundle --project /path/to/app --configuration Release
--output application.tar` compiles managed deployment input through the installed
SDK. Debug and Release select managed compilation settings. The archive contains
application assemblies, their managed dependencies and available portable symbols;
embedded resources and generated application code remain in those assemblies.
Runtime exports and platform implementation assemblies come from the host's matching runtime installation.
Copied content assets and
satellite assemblies retain their output paths in the archive.

For an HTTPS endpoint using a private CA, set `SSL_CERT_FILE` to a PEM certificate
bundle. CLI downloads and telemetry use that bundle as their trust roots
on every platform, while still verifying certificate validity and hostnames.
Without it, the operating system trust configuration applies.

## Telemetry

Release builds send anonymous command usage to `https://telemetry.isoplane.dev/v1/events`.
`-p:IsoplaneTelemetryEndpoint=URL` selects another endpoint. Other builds record and
send nothing unless that property is set. Pending events live under
`ISOPLANE_HOME/telemetry`; a later command sends earlier runs' events while it works.
`tools/TelemetryProtocol/command-event.schema.json` defines the event. The customer
reference page, generated from the same definitions, covers opting out and what
is collected.

The debugger includes Mono's MIT-licensed `debugger-libs`, whose license file
is included under `licenses/` in the tool package. It also needs Microsoft's
`Microsoft.VisualStudio.Shared.VSCodeDebugProtocol` library, which the tool
package does not contain and Microsoft licenses under
[its own terms](https://go.microsoft.com/fwlink/?linkid=832965). `isoplane setup`
names the library, shows that address and asks for agreement to the terms;
`--yes` gives that agreement without a prompt. With agreement, setup downloads the pinned package version from
nuget.org, checks the package and the assembly against the SHA-256 digests in
`tools/Isoplane.Debugging/DebugProtocolPackage.props`, stores the assembly in
`ISOPLANE_HOME/debugger` and records it in `installation.json`. Without
agreement, setup completes and debugging stays unavailable.
`isoplane debug-adapter` loads the assembly from that directory and exits with
an instruction to run setup when it is missing or another version. A build fails
when the published CLI contains the assembly.

A CLI built from this checkout gets the assembly without setup from the
restored package:
`dotnet msbuild tools/Isoplane.Debugging/Isoplane.Debugging.csproj -t:InstallDebugProtocolLibrary -p:IsoplaneHome=DIRECTORY`.
Task prepares `.build/PLATFORM/test-home` that way for the debugger tests.
