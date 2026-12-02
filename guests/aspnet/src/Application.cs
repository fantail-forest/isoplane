using System.Xml.Linq;
using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.DataProtection;
using Microsoft.AspNetCore.Http;
using Isoplane.AspNetCore;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Hosting;
using Microsoft.Extensions.Logging;

namespace AdapterFixture;

/// <summary>Exercises the ASP.NET transport, request scopes, and hosted startup.</summary>
public static class Application
{
    /// <summary>Runs the transport fixture and warms its ordinary, scoped and identified read routes.</summary>
    public static async Task Main(string[] args)
    {
        var builder = IsoplaneHosting.CreateBuilder(args);
        builder.Services.AddScoped<RequestScope>();
        builder.Services.AddHostedService<StartupService>();
        string? keyStoreRead = null;
        string? keyStoreAtStart = null;
        if (builder.Configuration["KeyStoreProbe"] is not null)
        {
            var keys = new List<XElement>();
            builder.Services.AddDataProtection().UseKeysFrom(
                (_, _) =>
                {
                    keyStoreRead = builder.Configuration["KeyStoreProbe"];
                    return Task.FromResult<IReadOnlyCollection<XElement>>(keys);
                },
                (_, element, _, _) => { keys.Add(element); return Task.CompletedTask; });
            Isoplane.Instance.Starting += () =>
            {
                keyStoreAtStart = keyStoreRead;
                return Task.CompletedTask;
            };
        }
        var app = builder.Build();
        app.Use(async (context, next) =>
        {
            if (!StartupService.Started) throw new InvalidOperationException("Hosted startup must complete before request middleware.");
            try { await next(context); }
            catch (OperationCanceledException) when (context.Request.Path == "/cancel")
            {
                context.RequestAborted = CancellationToken.None;
                context.Response.StatusCode = 499;
                await context.Response.WriteAsync("cancelled");
            }
        });
        app.MapGet("/", () => "Isoplane ASP.NET");
        app.MapGet("/logs", async context =>
        {
            context.RequestServices.GetRequiredService<ILoggerFactory>()
                .CreateLogger("AspNetLoggingFixture").LogWarning("aspnet-application-log");
            await context.Response.WriteAsync("aspnet logged");
        });
        app.MapPost("/echo", async context =>
        {
            context.Response.OnStarting(() =>
            {
                context.Response.Headers.Append("Set-Cookie", "a=one");
                context.Response.Headers.Append("Set-Cookie", "b=two");
                context.Response.Headers.Append("X-Query", context.Request.Query["tag"]);
                context.Response.Headers.Append("X-Input", context.Request.Headers["X-Input"]);
                return Task.CompletedTask;
            });
            context.Response.StatusCode = 201;
            await context.Request.Body.CopyToAsync(context.Response.Body);
        });
        app.MapGet("/key-store", (HttpContext context) =>
        {
            context.Response.Headers["X-Key-Store"] = keyStoreAtStart;
            return Task.CompletedTask;
        });
        app.MapGet("/request-id", async context =>
        {
            context.Response.Headers.Append("X-Request-Id", context.TraceIdentifier);
            await context.Response.WriteAsync("identified");
        });
        app.MapGet("/scope", async context =>
        {
            if (RequestScope.Active != 0) throw new InvalidOperationException("A previous request scope survived completion.");
            context.RequestServices.GetRequiredService<RequestScope>();
            await Task.Yield();
            if (RequestScope.Active != 1) throw new InvalidOperationException("A request must own exactly one scope.");
            await context.Response.WriteAsync("isolated");
        });
        app.MapGet("/cancel", async context =>
        {
            context.RequestServices.GetRequiredService<RequestScope>();
            await Task.Delay(Timeout.Infinite, context.RequestAborted);
        });
        app.MapGet("/departed/write", async context =>
        {
            await AwaitDepartureAsync(context);
            await context.Response.Body.WriteAsync("late"u8.ToArray());
            await context.Response.BodyWriter.WriteAsync("r"u8.ToArray());
            await context.Response.Body.FlushAsync();
            Departure.Observed += ";written";
        });
        app.MapGet("/departed/write-cancelled", async context =>
        {
            await AwaitDepartureAsync(context);
            try { await context.Response.Body.WriteAsync("late"u8.ToArray(), context.RequestAborted); }
            catch (OperationCanceledException error) { Departure.Observed += ";" + error.GetType().Name; }
        });
        app.MapGet("/departed/return", async context =>
        {
            await AwaitDepartureAsync(context);
            context.Response.StatusCode = 202;
            Departure.Observed += ";returned";
        });
        app.MapGet("/departure", () => Departure.Observed);
        app.MapGet("/stream", async context =>
        {
            await context.Response.Body.WriteAsync("A"u8.ToArray());
            await context.Response.Body.FlushAsync();
            using var gate = new System.Net.Sockets.TcpClient();
            await gate.ConnectAsync(System.Net.IPAddress.Loopback, int.Parse(context.Request.Query["port"].ToString()), context.RequestAborted);
            byte[] release = new byte[1];
            await gate.GetStream().ReadExactlyAsync(release, context.RequestAborted);
            if (release[0] == 0) throw new InvalidOperationException("The streaming fixture failed after publishing its first chunk.");
            await context.Response.Body.WriteAsync("B"u8.ToArray());
        });
        Isoplane.Template.Initializing += async () =>
        {
            await app.WarmupAsync("/");
            await app.WarmupAsync("/scope");
            await app.WarmupAsync("/request-id");
        };
        await app.RunAsync();
    }

    private static async Task AwaitDepartureAsync(HttpContext context)
    {
        var departed = new TaskCompletionSource();
        using (context.RequestAborted.Register(() => departed.SetResult())) await departed.Task;
        Departure.Observed = "aborted";
    }
}

internal static class Departure
{
    /// <summary>What the last departed request saw, for the next request on this instance to report.</summary>
    internal static string Observed = "";
}

internal sealed class RequestScope : IAsyncDisposable
{
    internal static int Active;
    public RequestScope() => Active++;
    public ValueTask DisposeAsync() { Active--; return ValueTask.CompletedTask; }
}

internal sealed class StartupService : IHostedService
{
    internal static bool Started;
    public async Task StartAsync(CancellationToken cancellationToken)
    {
        await Task.Yield();
        Started = true;
    }
    public Task StopAsync(CancellationToken cancellationToken)
    {
        Started = false;
        return Task.CompletedTask;
    }
}
