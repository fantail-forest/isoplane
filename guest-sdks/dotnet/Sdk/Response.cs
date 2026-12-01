using System;
using System.Collections.Generic;
using System.Threading.Tasks;
using Isoplane.Abi;
using Isoplane.Runtime;

namespace Isoplane;

/// <summary>The HTTP response an <see cref="HttpHandlerAttribute"/> method returns.</summary>
/// <remarks>
/// <para>
/// Create one with the static method that fits what you are sending:
/// </para>
/// <list type="bullet">
/// <item><description><see cref="Text"/> for plain text.</description></item>
/// <item><description><see cref="Json"/> for JSON you have already serialized to a string.</description></item>
/// <item><description><see cref="Bytes"/> for binary content with a content type, such as an image.</description></item>
/// <item><description><see cref="Raw"/> for bytes sent without a content type.</description></item>
/// <item><description><see cref="Http"/> to choose every header yourself, as a redirect or a cookie needs.</description></item>
/// <item><description><see cref="Stream"/> to send the body in pieces as it is produced, instead of building it all first.</description></item>
/// </list>
/// <para>
/// <see cref="Bytes"/>, <see cref="Raw"/> and <see cref="Http"/> keep the array they are given rather
/// than copying it, so do not change it after the call.
/// </para>
/// <para>
/// An ordinary unhandled handler exception produces status 500 if the response has not started,
/// or aborts it otherwise. Returning a response whose status is below 200 or whose headers are not
/// valid HTTP produces status 502.
/// </para>
/// <para>
/// An ASP.NET application does not use this type: it writes to <c>HttpContext.Response</c> as usual.
/// </para>
/// </remarks>
public sealed class Response
{
    private readonly ResponseStream? stream;

    internal Response(ushort status, IReadOnlyList<KeyValuePair<string, string>> headers, ResponseStream stream)
        : this(status, Array.Empty<byte>(), headers) => this.stream = stream;

    internal int Finish(ulong owner) => stream is null
        ? new ResponseHandle(owner, Status, Headers, Body, streaming: false).Finish()
        : stream.Finish();

    /// <summary>
    /// Starts a response whose body is sent in pieces as the handler produces them, and returns the
    /// writer for those pieces.
    /// </summary>
    /// <param name="status">The HTTP status code, such as 200.</param>
    /// <param name="headers">
    /// The response headers, one entry for each value. No header is added for you, so include
    /// <c>content-type</c>.
    /// </param>
    /// <returns>The writer for the body.</returns>
    /// <remarks>
    /// <para>
    /// Use it when the body is large, or produced over time, and the client should receive each piece
    /// without waiting for the rest. Write the pieces with <see cref="ResponseStream.WriteAsync"/>,
    /// then return the result of <see cref="ResponseStream.Complete"/> from the handler.
    /// </para>
    /// <para>
    /// The status and headers are sent when this method is called, so they cannot change afterwards,
    /// and the handler can no longer answer with a different response. Call it at most once for a
    /// request: a second call throws <c>InvalidOperationException</c>.
    /// </para>
    /// <para>
    /// If the handler throws an exception after this call, the client cannot be sent an error status,
    /// because it already has the status and the pieces written so far. The body is broken off
    /// instead of being ended normally, so the client can tell the response is incomplete.
    /// </para>
    /// </remarks>
    /// <example>
    /// <code>
    /// [HttpHandler]
    /// public static async Task&lt;Response&gt; HandleAsync(Request request)
    /// {
    ///     var response = Response.Stream(200, [new("content-type", "text/plain; charset=utf-8")]);
    ///     for (var remaining = 3; remaining > 0; remaining--)
    ///         await response.WriteAsync(Encoding.UTF8.GetBytes($"{remaining}\n"), request.Aborted);
    ///     return response.Complete();
    /// }
    /// </code>
    /// </example>
    public static ResponseStream Stream(ushort status, IReadOnlyList<KeyValuePair<string, string>> headers) => new(DispatchPartition.Owner, status, headers);

    internal ushort Status { get; }
    internal byte[] Body { get; }
    internal IReadOnlyList<KeyValuePair<string, string>> Headers { get; }

    private Response(ushort status, byte[] body, string? contentType)
    {
        Status = status;
        Body = body;
        Headers = contentType is null ? Array.Empty<KeyValuePair<string, string>>() :
            new[] { new KeyValuePair<string, string>("content-type", contentType) };
    }

    private Response(ushort status, byte[] body, IReadOnlyList<KeyValuePair<string, string>> headers)
    {
        Status = status;
        Body = body;
        Headers = headers;
    }

    /// <summary>Creates a response with exactly the status, body and headers you give it.</summary>
    /// <param name="status">The HTTP status code, such as 200 or 302.</param>
    /// <param name="body">The response body; pass an empty array for none.</param>
    /// <param name="headers">
    /// The response headers, one entry for each value. To send a header twice, as with two cookies,
    /// add two entries with the same name.
    /// </param>
    /// <remarks>
    /// Use it when the other methods do not set the headers you need: a redirect's <c>location</c>, a
    /// <c>set-cookie</c>, caching headers. No header is added for you, so include <c>content-type</c>
    /// when the response has a body.
    /// </remarks>
    /// <example>
    /// A redirect:
    /// <code>
    /// return Response.Http(302, [], [new("location", "/login")]);
    /// </code>
    /// </example>
    public static Response Http(ushort status, byte[] body, IReadOnlyList<KeyValuePair<string, string>> headers) =>
        new(status, body, headers);

    /// <summary>
    /// Creates a plain-text response, sent as UTF-8 with the content type
    /// <c>text/plain; charset=utf-8</c>.
    /// </summary>
    /// <param name="body">The text to send.</param>
    /// <param name="status">The HTTP status code.</param>
    public static Response Text(string body, ushort status = 200) =>
        new(status, System.Text.Encoding.UTF8.GetBytes(body), "text/plain; charset=utf-8");

    /// <summary>
    /// Creates a JSON response from text that is already JSON, sent as UTF-8 with the content type
    /// <c>application/json</c>.
    /// </summary>
    /// <param name="json">
    /// The JSON text. It is sent as it is: serialize an object first, for example with
    /// <c>JsonSerializer.Serialize</c>. The text is not checked for being valid JSON.
    /// </param>
    /// <param name="status">The HTTP status code.</param>
    /// <example>
    /// <code>
    /// return Response.Json(JsonSerializer.Serialize(greeting, AppJson.Default.Greeting));
    /// </code>
    /// </example>
    public static Response Json(string json, ushort status = 200) =>
        new(status, System.Text.Encoding.UTF8.GetBytes(json), "application/json");

    /// <summary>Creates a response from bytes, sent without a content type.</summary>
    /// <param name="body">The bytes to send. The array is kept, not copied: do not change it after the call.</param>
    /// <param name="status">The HTTP status code.</param>
    /// <remarks>
    /// A client usually needs to be told what it is receiving, so prefer <see cref="Bytes"/>. Use this
    /// for a body no client will interpret, or when the content type does not matter.
    /// </remarks>
    public static Response Raw(byte[] body, ushort status = 200) =>
        new(status, body, (string?)null);

    /// <summary>Creates a response from bytes with the content type you name, such as <c>image/png</c>.</summary>
    /// <param name="body">The bytes to send. The array is kept, not copied: do not change it after the call.</param>
    /// <param name="contentType">
    /// The value of the <c>content-type</c> header. Null sends no content type, as <see cref="Raw"/> does.
    /// </param>
    /// <param name="status">The HTTP status code.</param>
    public static Response Bytes(byte[] body, string? contentType, ushort status = 200) =>
        new(status, body, contentType);
}
