using System;
using System.Collections.Generic;
using System.IO;
using System.Threading.Tasks;
using Isoplane.Runtime;

namespace Isoplane.Abi;

internal sealed class ResponseHandle
{
    private readonly int handle;
    private readonly ulong owner;
    private bool finished;

    internal ResponseHandle(ulong owner, ushort status, IReadOnlyList<KeyValuePair<string, string>> headers, byte[] body, bool streaming)
    {
        this.owner = owner;
        var writer = new PostcardWriter(body.Length + 64);
        ResponseHead.Encode(writer, status, headers, body, streaming);
        unsafe
        {
            fixed (byte* pointer = writer.Span)
                handle = H.RespNew(pointer, writer.Span.Length, (long)owner);
        }
        if (handle <= 0) throw new InvalidOperationException("The host refused response creation; the dispatch may already have published response headers.");
    }

    internal async Task WriteAsync(ReadOnlyMemory<byte> bytes)
    {
        if (finished) throw new InvalidOperationException("The host response is already finished.");
        int response = handle;
        var result = await FutureTable.Start(owner, () =>
        {
            unsafe
            {
                fixed (byte* pointer = bytes.Span)
                    return H.RespWrite(response, pointer, bytes.Length);
            }
        }).Completion.ConfigureAwait(true);
        // Cancelled: the requester has gone, so the bytes go nowhere and the write completes, as
        // ASP.NET Core's own servers complete a write to an aborted response.
        if (result.Kind == ResultKind.Ok || result.Err == FutureError.Cancelled) return;
        throw new IOException($"The response body could not be sent: the host reported {result.Err}.");
    }

    internal int Finish()
    {
        if (finished) throw new InvalidOperationException("The host response is already finished.");
        finished = true;
        H.RespFinish(handle);
        return handle;
    }
}
