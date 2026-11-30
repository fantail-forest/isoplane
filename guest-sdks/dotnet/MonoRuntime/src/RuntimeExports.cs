using System.Diagnostics.CodeAnalysis;
using Isoplane.Runtime;
using Guest = Isoplane.Abi.Exports<Isoplane.MonoRuntime.PackageRouter>;

namespace Isoplane.MonoRuntime;

internal static class RuntimeExports
{
    [DynamicDependency(DynamicallyAccessedMemberTypes.PublicMethods, typeof(RuntimeExports))]
    public static void Main() { }

    public static int Alloc(int size, int align)
    {
#if ISOPLANE_LOCAL_DEBUG
        using var asyncState = AsyncDebugging.Enter();
#endif
        return Guest.Alloc(size, align);
    }

    public static long Handle(int ptr, int len)
    {
#if ISOPLANE_LOCAL_DEBUG
        using var asyncState = AsyncDebugging.Enter();
#endif
        return Guest.Handle(ptr, len);
    }

    public static long Wake(long future, int ptr, int len)
    {
#if ISOPLANE_LOCAL_DEBUG
        using var asyncState = AsyncDebugging.Enter();
#endif
        return Guest.Wake(future, ptr, len);
    }

    public static long Initialize()
    {
#if ISOPLANE_LOCAL_DEBUG
        using var asyncState = AsyncDebugging.Enter();
#endif
        return Guest.Initialize();
    }

    public static long InitializeRuntime()
    {
#if ISOPLANE_LOCAL_DEBUG
        using var asyncState = AsyncDebugging.Enter();
#endif
        return Guest.InitializeRuntime();
    }

    public static void GcHint(int pressure)
    {
#if ISOPLANE_LOCAL_DEBUG
        using var asyncState = AsyncDebugging.Enter();
#endif
        Guest.GcHint(pressure);
    }
}
