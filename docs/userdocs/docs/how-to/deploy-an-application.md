---
title: Deploy to your own host
---

A deployment makes an already-built bundle the selected version of one app on
this host. `isoplaned deploy` initializes the app, captures its template, and
records that selection in the host’s state directory. You can run it with the
daemon stopped or running.

- [Set up a new host](#set-up-a-new-host) with the daemon stopped. Deploy the apps you want to serve, then start the daemon.
- [Add or update an app on a running host](#add-or-update-an-app-on-a-running-host). The same deploy command activates the app for new requests while the other apps keep serving.

## Build the bundle

```bash
isoplane bundle --project /path/to/application --configuration Release --output application.tar
```

The archive contains application assemblies, managed dependencies and content
assets, including `appsettings` files. User Secrets and launch-profile settings
stay on the development machine. Keep secrets out of files included in the bundle.

Copy the archive to the host using your own deployment pipeline. Preparation on
the host does not invoke a project build or require the source files.

## Set up a new host

### Install and configure the daemon {#configure-the-host}

`isoplaned` runs on Linux only. It starts instances from prepared templates
using memory-management facilities that only Linux provides, so it is not built
for macOS or Windows for now. The SDK and the `isoplane` command run on all
three; see [Install](install.md).

Install the `isoplaned` binary and the matching SDK runtime files. The node archive
contains the binary, a `runtimes` directory, license notices, checksums, and an optional systemd
service installer. Run the host commands below as the operating-system user that
owns the host's state, with `isoplaned` on PATH.

Create `host.toml`:

```toml
# One explicit local namespace owns all applications on this host.
owner = "local"

# Relative paths resolve beside this configuration file.
# The host creates this directory with owner-only access.
data_dir = "state"

[proxy]
# Put a TLS reverse proxy in front of this listener for public HTTPS.
listen = "127.0.0.1:8080"

[preparation]
# The directory containing inventory.json and the installed SDK runtimes.
runtimes = "/opt/isoplane/current/runtimes"
# These bounds apply while preparing a new application.
initialization_occupancy_ms = 30000
initialization_wall_ms = 120000
initialization_log_bytes = 1048576

[[apps]]
# Exact host names, without a scheme, path or port. Requests may include a port.
hosts = ["api.example.com"]
[apps.manifest]
# The name selected by deploy --app.
name = "my-api"
# Optional soft memory allowance in bytes (default: 512 MiB).
# guest_memory_bytes = 536870912

# Optional per-application overrides; omitted fields use the defaults.
# [apps.manifest.resource_limits]
# instances_per_application = 16
# occupancy_ms_per_dispatch = 300000
# instance_open_connections = 32
# pending_futures_per_dispatch = 4096
# package_bytes = 52428800
```

Use the runtime directory from your installation if it differs from the example.
Add another `[[apps]]` block and manifest for each additional application. Host
names must not overlap between applications.

Application limits use the [numeric resource defaults](../concepts/resource-limits.md).
The daemon validates application memory limits against its engine capacity.

### Deploy the initial apps, then start serving

Leave the daemon stopped. Run the following command on the host for `my-api`.
If the app needs [settings](#supply-application-settings), configure them before
deploying so initialization can use them.

```bash
isoplaned deploy --config host.toml --app my-api --bundle application.tar
```

Repeat the deploy command for each app in `host.toml`, using its name and bundle.
At startup the daemon loads the selected version of every listed app. Once each
has a selection, start the listener:

```bash
isoplaned serve --config host.toml
```

Check routing directly:

```bash
curl -H 'Host: api.example.com' http://127.0.0.1:8080/
```

Configure your reverse proxy to preserve the application's Host name. Unknown or
malformed Host values do not select an application. Without a Host header, an
absolute request URL can select its configured hostname; other requests without
a Host do not select an application. TLS termination, public DNS and any routing
between machines belong to your deployment setup.

## Supply application settings

Store application configuration in a flat JSON object whose keys use .NET's
colon-delimited names, for example `{"ConnectionStrings:Main":"..."}`. Keep the file
owned by the daemon user with mode `0600`, outside the application bundle.

Add one `[[application_settings]]` entry per settings file. Match `application` to
the name in the corresponding `[apps.manifest]`. Paths are relative to `host.toml`:

```toml
[[application_settings]]
application = "my-api"
configuration_file = "my-api.settings.json"
# Optional: permit this app to connect to a specific private IP and port.
# allowed_destinations = ["127.0.0.1:5432"]
```

Private and internal network destinations are blocked by default. Use
`allowed_destinations` for exact IP-and-port exceptions, such as an operator-run
database. These exceptions apply during preparation and execution, and changes
require redeployment along with configuration changes.

Preparation captures these settings in an owner-only file bound to the exact
application, version and prepared artifact. Settings encryption belongs to the
operator's settings store; the host does not provide it. Editing the source file does not change a running application or a
previously prepared selection. Redeploy the affected bundle to capture and activate new values. Keep the host's state directory private: it contains settings snapshots and
initialized application memory, which can include secrets.

## Add or update an app on a running host

Leave the daemon running. To add billing alongside `my-api`, copy its bundle to
the host as `billing.tar` and append the following entries to the daemon’s
`host.toml`. This example uses a separate `billing.settings.json` file.

```toml
[[apps]]
hosts = ["billing.example.com"]
[apps.manifest]
name = "billing"

[[application_settings]]
application = "billing"
configuration_file = "billing.settings.json"
```

Deploy billing, then send a request to its new hostname:

```bash
isoplaned deploy --config host.toml --app billing --bundle billing.tar
curl -H 'Host: billing.example.com' http://127.0.0.1:8080/
```

To update billing later, copy the replacement bundle and repeat the deploy
command. `isoplaned deploy` prepares the bundle while the daemon continues
serving, then contacts the daemon through a Unix socket in its private state
directory. A preparation failure or a hostname
conflict leaves the previous version serving.

The daemon maps the new template before switching traffic. Even if the old app is
idle, the pool needs room for another instance and its memory and tables. If a
limit is reached, the current version keeps serving. To replace it with the
existing capacity, stop the daemon, deploy just that app offline, then start the
daemon. This interrupts all apps on the host.

To increase capacity for future live deployments, check which limit the error
names. In `host.toml`, `[engine].max_instances` sizes the instance and memory
pools. The table pool defaults to the same count. If you set
`[engine].total_tables` explicitly, increase that setting for a table shortage.
Changing the effective table count makes existing prepared templates incompatible.
Before resizing, have the bundles and settings for every configured app ready.
Stop the daemon, change the limits, and run `isoplaned deploy` for each app
using the updated config. Start the daemon after every deployment succeeds.

Once the command reports success with `restart_required: false`, new billing
requests use the new version, including requests on existing keep-alive
connections. A session that makes several requests can therefore reach both versions.
A request already routed to the previous version can finish there,
including its streaming response. If any such requests remain at cutover,
`draining` names their version. Deployment adds no drain timeout. Normal request
limits and cancellation still apply. Instances of both versions count toward
billing’s instance limit while they overlap. The other apps keep serving their current
versions. To roll back, deploy the older bundle again.

A live deploy applies only the named app’s manifest, settings and hostnames.
Changes to daemon-wide settings such as listener addresses require a restart.

Each preparation captures the application's initialization state. Prepared
artifacts are specific to the engine, runtime and machine capabilities used to
create them. After a host upgrade, redeploy bundles if startup reports an
incompatible artifact. The daemon refuses incompatible state before serving.

Application logs appear on the daemon's standard output and error streams. Use
your service manager or log collector to retain them. With the supplied systemd
service, use `journalctl -u isoplaned`.
