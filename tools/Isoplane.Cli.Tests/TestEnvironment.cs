using System.Runtime.CompilerServices;

namespace Isoplane.Cli.Tests;

internal static class TestEnvironment
{
    [ModuleInitializer]
    internal static void DisableCliTelemetry() =>
        Environment.SetEnvironmentVariable(TelemetryVariables.OptOut.Name, "1");
}
