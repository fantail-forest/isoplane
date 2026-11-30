using System.Runtime.CompilerServices;

internal static class TestEnvironment
{
    [ModuleInitializer]
    internal static void DisableCliTelemetry() =>
        Environment.SetEnvironmentVariable("ISOPLANE_TELEMETRY_OPTOUT", "1");
}
