using System;
using System.Threading.Tasks;
using Mono.Debugger.Soft;

namespace Mono.Debugging.Soft;

public partial class SoftDebuggerSession
{
    private Task configureSymbolSources;

    private async Task LoadAssemblySymbolsAsync(AssemblyMirror assembly)
    {
        try
        {
            // The debugger uses symbols from the guest and the local bundle. The
            // library expects a list even when there are no symbol servers.
            await (configureSymbolSources ??= DebugSymbolsManager.SetSymbolServerUrl([]));
            await DebugSymbolsManager.TryLoadSymbolFromSymbolServerIfNeeded(assembly);
        }
        catch (Exception error)
        {
            OnDebuggerOutput(true, $"Loading assembly symbols failed: {error}\n");
        }
    }
}
