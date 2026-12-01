using System;
using System.Linq;
using System.Reflection;
using System.Security.Cryptography;
using System.Threading;
using System.Threading.Tasks;
using Isoplane;

namespace Alpha;

/// <summary>Answers after one host timer, so each request parks once.</summary>
public static class Handler
{
    private static bool libraryLoadedDuringInitialization;
    private static Timer? heartbeat;
    private static int beats;
    private static Action? onHeartbeat;
    private static readonly SemaphoreSlim gate = new(0);
    private static byte[] initializedRandomness = Array.Empty<byte>();

    /// <summary>Warms the response path before template capture.</summary>
    [TemplateInitializer]
    public static Task InitializeAsync()
    {
        libraryLoadedDuringInitialization = AppDomain.CurrentDomain.GetAssemblies()
            .Any(assembly => assembly.GetName().Name == "Beta.Library");
        GC.KeepAlive(Answer("/warmup"));
        return Task.CompletedTask;
    }

    /// <summary>Captures a cryptographic draw before cloning, alongside the ordinary warmup.</summary>
    public static Task CaptureRandomnessAsync()
    {
        initializedRandomness = RandomNumberGenerator.GetBytes(32);
        return InitializeAsync();
    }

    /// <summary>Answers <c>alpha:</c> and the request path.</summary>
    [HttpHandler]
    public static async Task<Response> HandleAsync(Request req)
    {
        // One request waits on a gate that another opens, with no host future
        // between them.
        if (req.Path == "/gate/wait")
        {
            await gate.WaitAsync().ConfigureAwait(false);
            Console.WriteLine("resumed after the gate opened");
            var stream = Response.Stream(200, [new("x-route", req.Path)]);
            await stream.WriteAsync("resumed"u8.ToArray());
            return stream.Complete();
        }
        if (req.Path == "/gate/open")
        {
            gate.Release();
            return Response.Text("opened");
        }
        if (req.Path is "/stream/no-flow" or "/stream/heartbeat")
        {
            ResponseStream Start() => Response.Stream(201, [new("x-route", req.Path)]);
            Task<ResponseStream> started;
            if (req.Path == "/stream/no-flow")
            {
                using (ExecutionContext.SuppressFlow())
                    started = Task.Run(Start);
            }
            else
            {
                var ready = new TaskCompletionSource<ResponseStream>(TaskCreationOptions.RunContinuationsAsynchronously);
                var context = ExecutionContext.Capture()!;
                onHeartbeat = () => ExecutionContext.Run(context, _ =>
                {
                    try { ready.SetResult(Start()); }
                    catch (Exception error) { ready.SetException(error); }
                }, null);
                started = ready.Task;
            }
            var writer = await started;
            await writer.WriteAsync("ready"u8.ToArray());
            return writer.Complete();
        }
        if (req.Path == "/load-library")
        {
            Assembly library = Assembly.Load("Beta.Library");
            await Task.Delay(TimeSpan.FromMilliseconds(50)).ConfigureAwait(false);
            return Response.Text($"initialized={libraryLoadedDuringInitialization};loaded={library.GetName().Name}");
        }
        await Task.Delay(TimeSpan.FromMilliseconds(50)).ConfigureAwait(false);
        if (req.Path == "/randomness")
            return Response.Text(Convert.ToHexString(initializedRandomness) + ":" +
                Convert.ToHexString(RandomNumberGenerator.GetBytes(32)));
        if (req.Path == "/beats") return Response.Text($"beats={beats}");
        return Answer(req.Path);
    }

    private static Response Answer(string path) => Response.Text("alpha:" + path);

    /// <summary>A public static method of the wrong shape to be recorded as the handler.</summary>
    public static string Describe() => "not a handler";

    /// <summary>
    /// A method of the right shape to be recorded as the initializer, which returns with a
    /// periodic timer and an awaited delay still running.
    /// </summary>
    public static Task LeaveTimersRunningAsync()
    {
        heartbeat = new Timer(Beat, null, TimeSpan.FromSeconds(30), TimeSpan.FromSeconds(30));
        _ = PollAsync();
        return Task.CompletedTask;
    }

    /// <summary>
    /// A method of the right shape to be recorded as the initializer, which leaves a frequent periodic timer running.
    /// </summary>
    public static Task StartHeartbeatAsync()
    {
        heartbeat = new Timer(LoggedBeat, null, TimeSpan.FromMilliseconds(20), TimeSpan.FromMilliseconds(20));
        return Task.CompletedTask;
    }

    private static void Beat(object? state) => beats++;

    private static void LoggedBeat(object? state)
    {
        beats++;
        Console.WriteLine("heartbeat");
        Interlocked.Exchange(ref onHeartbeat, null)?.Invoke();
    }

    private static async Task PollAsync() => await Task.Delay(TimeSpan.FromSeconds(45));
}
