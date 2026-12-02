using System;
using System.Diagnostics;
using System.Security.Cryptography;
using System.Threading.Tasks;
using Isoplane;

namespace Isoplane.App;

internal static class ActivationProbe
{
    /// <summary>
    /// Given a seed, so only the app can reseed it: the activation hook is what keeps two copies
    /// of the template from drawing the same sequence.
    /// </summary>
    private static Random _seeded = Fresh();
    private static readonly Random Unseeded = new();
    private static readonly Random UnseededDerived = new Derived();
    private static readonly Random FixedSeed = new(42);
    private static int _activations;
    private static int _initializations;
    private static string _preparedSetting = "";
    private static string _preparedWork = "waiting";

    [TemplateInitializer]
    public static async Task InitializeAsync()
    {
        await Task.Yield();
        _initializations++;
        _preparedSetting = RuntimeConfiguration.ReadValues()["probe"];
        _ = Guid.NewGuid();
        _ = Random.Shared.Next();
        _ = ActivityTraceId.CreateRandom();
        _ = Unseeded.Next();
        _ = UnseededDerived.Next();
        _ = FixedSeed.Next();
        _ = ObserveStartupAsync();
    }

    private static async Task ObserveStartupAsync()
    {
        await Task.Yield();
        _preparedWork = Instance.HasStarted ? "after-start" : "before-start";
    }

    [InstanceStart]
    public static async Task ActivatedAsync()
    {
        await Task.Yield();
        if (RuntimeConfiguration.ReadValues().ContainsKey("activation-timer"))
            await Task.Delay(1);
        if (RuntimeConfiguration.ReadValues().ContainsKey("activation-failure"))
            throw new InvalidOperationException("activation probe failed");
        _activations++;
        _seeded = Fresh();
    }

    private static Random Fresh() => new(RandomNumberGenerator.GetInt32(int.MaxValue));

    private sealed class Derived : Random;

    [HttpHandler]
    public static Task<Response> HandleAsync(Request request)
    {
        switch (request.Path)
        {
            case "/guid":
                return Task.FromResult(Response.Bytes(Guid.NewGuid().ToByteArray(), "application/octet-stream"));
            case "/draw":
                return Task.FromResult(Response.Text(_seeded.Next().ToString("X8")));
            case "/shared-draw":
                return Task.FromResult(Response.Text(Random.Shared.Next().ToString("X8")));
            case "/trace-id":
                return Task.FromResult(Response.Text(ActivityTraceId.CreateRandom().ToHexString()));
            case "/unseeded-draw":
                return Task.FromResult(Response.Text(Unseeded.Next().ToString("X8")));
            case "/unseeded-derived-draw":
                return Task.FromResult(Response.Text(UnseededDerived.Next().ToString("X8")));
            case "/fixed-seed-draw":
                return Task.FromResult(Response.Text(FixedSeed.Next().ToString("X8")));
            case "/prepared-setting":
                return Task.FromResult(Response.Text(_preparedSetting));
            case "/prepared-work":
                return Task.FromResult(Response.Text(_preparedWork));
            case "/initializations":
                return Task.FromResult(Response.Text(_initializations.ToString()));
            case "/activations":
                return Task.FromResult(Response.Text(_activations.ToString()));
            default:
                throw new ArgumentException("Unknown activation probe path.", nameof(request));
        }
    }
}
