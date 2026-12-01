using System;
using Isoplane.Abi;
using System.Runtime.CompilerServices;
using System.Threading;

namespace Isoplane.Runtime;

/// <summary>
/// The runtime's thread-pool queue, partitioned by dispatch. Work queued under
/// a dispatch's execution context waits for a slice of that dispatch. An
/// inline continuation retains its execution context across slices.
/// </summary>
internal static class DispatchPartition
{
    // Native socket and timer calls originate below the SDK. Notify the host
    // when .NET installs or restores a continuation's execution context.
    private static readonly AsyncLocal<long> NativeOwner = new(change =>
    {
        if (OperatingSystem.IsWasi())
        {
            long id = change.CurrentValue;
            H.NativeIoDispatch(id == 0 || GuestDispatch.InProgressOnInstance((ulong)id) ? id : unchecked((long)FutureTable.InstanceLane));
        }
    });

    // A no-flow work item has no captured context. The WASI thread pool runs
    // it in its owner's slice, and background slices have no current request.
    internal static ulong Owner
    {
        get
        {
            var captured = (ulong)NativeOwner.Value;
            return captured != 0 ? captured : GuestDispatch.Current?.Id ?? 0;
        }
    }

    /// <summary>Opens a partition for a dispatch that has begun.</summary>
    internal static void Open(ulong dispatch)
    {
        // Only a guest's runtime partitions its thread pool; tooling and tests
        // run the SDK on a desktop runtime, which has neither the queue nor the accessors.
        if (OperatingSystem.IsWasi()) Open(null, (long)dispatch);
    }

    /// <summary>Begins a slice of the dispatch: the work waiting for it becomes runnable.</summary>
    internal static void Enter(ulong dispatch)
    {
        if (OperatingSystem.IsWasi()) Enter(null, (long)dispatch);
    }

    /// <summary>Begins a slice of no dispatch: only instance work is runnable.</summary>
    internal static void EnterInstance()
    {
        if (OperatingSystem.IsWasi()) Enter(null, 0);
    }

    /// <summary>Whether work queued in another slice is waiting for the dispatch.</summary>
    internal static bool HasWaiting(ulong dispatch) =>
        OperatingSystem.IsWasi() && HasWaiting(null, (long)dispatch);

    /// <summary>Closes the dispatch's partition: what still waits for it becomes the instance's.</summary>
    internal static void Close(ulong dispatch)
    {
        if (OperatingSystem.IsWasi()) Close(null, (long)dispatch);
    }

    /// <summary>
    /// Records <paramref name="dispatch"/> on the current execution context
    /// until disposed, so everything the dispatch's code starts carries it.
    /// </summary>
    internal static Marked Mark(ulong dispatch)
    {
        var previous = NativeOwner.Value;
        if (OperatingSystem.IsWasi()) Local(null).Value = (long)dispatch;
        NativeOwner.Value = (long)dispatch;
        return new Marked(previous);
    }

    internal readonly struct Marked : IDisposable
    {
        private readonly long _previous;
        internal Marked(long previous) => _previous = previous;
        public void Dispose()
        {
            NativeOwner.Value = _previous;
            if (OperatingSystem.IsWasi()) Local(null).Value = _previous;
        }
    }

    [UnsafeAccessor(UnsafeAccessorKind.StaticMethod, Name = "IsoplaneDispatch")]
    private static extern AsyncLocal<long> Local(ExecutionContext? anchor);

    [UnsafeAccessor(UnsafeAccessorKind.StaticMethod, Name = "IsoplaneOpen")]
    private static extern void Open(ExecutionContext? anchor, long dispatch);

    [UnsafeAccessor(UnsafeAccessorKind.StaticMethod, Name = "IsoplaneEnter")]
    private static extern void Enter(ExecutionContext? anchor, long dispatch);

    [UnsafeAccessor(UnsafeAccessorKind.StaticMethod, Name = "IsoplaneHasWaiting")]
    private static extern bool HasWaiting(ExecutionContext? anchor, long dispatch);

    [UnsafeAccessor(UnsafeAccessorKind.StaticMethod, Name = "IsoplaneClose")]
    private static extern void Close(ExecutionContext? anchor, long dispatch);
}
