using System;
using System.Runtime.CompilerServices;
using Isoplane.Abi;
using System.Threading;

namespace Isoplane.Runtime;

internal static class ManagedWork
{
    private static bool _serving;
    private static bool _yield;
    internal static void BeginServingSlice()
    {
        _yield = false;
        if (!_serving && OperatingSystem.IsWasi())
        {
            SetHandoffProbe(null, HandoffRequested);
            _serving = true;
        }
    }

    internal static bool HandoffRequested() =>
        _serving && (_yield || (_yield = H.WorkerHandoff() != 0));

    [UnsafeAccessor(UnsafeAccessorKind.StaticMethod, Name = "IsoplaneSetHandoffProbe")]
    private static extern void SetHandoffProbe(ExecutionContext? anchor, Func<bool> probe);

    /// <summary>Runs a bounded batch from this execution scope's runtime and continuation queues.</summary>
    internal static void Drain(GuestDispatch? dispatch = null)
    {
        var context = dispatch?.Context ?? IsoplaneSynchronizationContext.Instance;
        RunReady(null!);
        SynchronizationContext.SetSynchronizationContext(context);
        context.Drain();
    }

    [UnsafeAccessor(UnsafeAccessorKind.StaticMethod, Name = "RunWasiEventLoopOnce")]
    private static extern void RunReady(Thread thread);
}
