using System.Threading.Tasks;
using Isoplane;

namespace Acceptance;

/// <summary>The runtime acceptance application.</summary>
public static class Application
{
    private static AcceptanceHandler handler = null!;

    /// <summary>Constructs the behaviour families during initialization, so the template carries them.</summary>
    [TemplateInitializer]
    public static async Task InitializeAsync()
    {
        handler = new AcceptanceHandler();
        if (RuntimeConfiguration.ReadValues().TryGetValue("TlsWarmupPort", out string? port))
        {
            await Tls.EchoAsync("127.0.0.1", port, "01");
            await Tls.EchoAsync("127.0.0.1", port, "02");
        }
    }

    /// <summary>Serves the runtime behaviour probes.</summary>
    [HttpHandler]
    public static Task<Response> HandleAsync(Request request) => handler.HandleAsync(request);
}
