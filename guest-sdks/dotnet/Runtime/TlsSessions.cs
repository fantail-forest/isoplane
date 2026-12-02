using System;
using System.Net.Security;
using System.Runtime.CompilerServices;

namespace Isoplane.Runtime;

internal static class TlsSessions
{
    internal static void SetPreparingTemplate(bool preparing)
    {
        if (OperatingSystem.IsWasi())
            SetPreparingTemplate(null!, preparing);
    }

    [UnsafeAccessor(UnsafeAccessorKind.StaticMethod, Name = "set_IsoplaneTemplatePreparing")]
    private static extern void SetPreparingTemplate(SslStream stream, bool preparing);
}
