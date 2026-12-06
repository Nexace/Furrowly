using System.IO.Pipes;
using System.Text.Json;
using Community.PowerToys.Run.Plugin.Furrowly;

namespace Furrowly.Tests;

public class PipeClientTests
{
    private static string NewName() => "furrowly-test-" + Guid.NewGuid().ToString("N");

    private static NamedPipeServerStream NewServer(string name) =>
        new(name, PipeDirection.InOut, 1, PipeTransmissionMode.Byte, PipeOptions.Asynchronous);

    private static CancellationToken Timeout() => new CancellationTokenSource(TimeSpan.FromSeconds(10)).Token;

    private static async Task<JsonDocument> ReadRequest(Stream s, CancellationToken ct) =>
        JsonDocument.Parse(await Frame.ReadAsync(s, Frame.MaxRequest, ct));

    private static readonly SearchParams Params = new("tokio", "local", 8, false);

    [Fact]
    public async Task PipeClient_HelloThenSearch()
    {
        var ct = Timeout();
        var name = NewName();
        using var server = NewServer(name);
        using var client = new PipeClient(name, _ => true, connectTimeoutMs: 5000);

        JsonDocument? hello = null, search = null;
        var serving = Task.Run(async () =>
        {
            await server.WaitForConnectionAsync(ct);
            hello = await ReadRequest(server, ct);
            await Frame.WriteAsync(server, Fixtures.Bytes("hello.response.json"), ct);
            search = await ReadRequest(server, ct);
            await Frame.WriteAsync(server, Fixtures.Bytes("search.response.json"), ct);
        }, ct);

        var response = await client.CallAsync<SearchResponse>("search", Params, ct);
        await serving;

        var h = hello!.RootElement;
        Assert.Equal("2.0", h.GetProperty("jsonrpc").GetString());
        Assert.Equal(1, h.GetProperty("id").GetInt32());
        Assert.Equal("hello", h.GetProperty("method").GetString());
        Assert.StartsWith("furrowly-powertoys/", h.GetProperty("params").GetProperty("client").GetString());
        Assert.Equal(1, h.GetProperty("params").GetProperty("versions")[0].GetInt32());

        var s = search!.RootElement;
        Assert.Equal(2, s.GetProperty("id").GetInt32());
        Assert.Equal("search", s.GetProperty("method").GetString());
        var p = s.GetProperty("params");
        Assert.Equal("tokio", p.GetProperty("query").GetString());
        Assert.Equal("local", p.GetProperty("mode").GetString());
        Assert.Equal(8, p.GetProperty("limit").GetInt32());
        Assert.False(p.GetProperty("record_history").GetBoolean());

        Assert.Equal(3, response.Results.Count);
        Assert.Equal("Tokio - An asynchronous Rust runtime", response.Results[0].Title);
        Assert.Equal("live", response.Results[0].Origin.Kind);
        Assert.Equal("duckduckgo", response.Results[0].Origin.Provider);
        Assert.Equal(1764806400L, response.Results[1].FetchedAt);
    }

    [Fact]
    public async Task PipeClient_RejectsOtherOwner()
    {
        var ct = Timeout();
        var name = NewName();
        using var server = NewServer(name);
        using var client = new PipeClient(name, _ => false, connectTimeoutMs: 5000);

        var accepted = server.WaitForConnectionAsync(ct);
        var ex = await Assert.ThrowsAsync<CoreException>(() => client.CallAsync<SearchResponse>("search", Params, ct));
        Assert.Equal(CoreErrorKind.OwnerMismatch, ex.Kind);
        Assert.Equal("Furrowly core is owned by another user.", ex.Message);

        // Nothing was sent: the server sees the connection close with no bytes.
        await accepted;
        Assert.Equal(0, await server.ReadAsync(new byte[1], ct));
    }

    [Fact]
    public async Task PipeClient_ReportsUnavailableWhenNoServer()
    {
        using var client = new PipeClient(NewName(), _ => true, connectTimeoutMs: 100);
        var ex = await Assert.ThrowsAsync<CoreException>(() => client.CallAsync<SearchResponse>("search", Params, Timeout()));
        Assert.Equal(CoreErrorKind.Unavailable, ex.Kind);
        Assert.Equal("Furrowly core isn't running.", ex.Message);
    }

    [Fact]
    public async Task PipeClient_ReportsUnsupportedVersion()
    {
        var ct = Timeout();
        var name = NewName();
        using var server = NewServer(name);
        using var client = new PipeClient(name, _ => true, connectTimeoutMs: 5000);

        var serving = Task.Run(async () =>
        {
            await server.WaitForConnectionAsync(ct);
            await ReadRequest(server, ct);
            await Frame.WriteAsync(server, Fixtures.Bytes("error.unsupported_version.json"), ct);
        }, ct);

        var ex = await Assert.ThrowsAsync<CoreException>(() => client.CallAsync<SearchResponse>("search", Params, ct));
        await serving;
        Assert.Equal(CoreErrorKind.Incompatible, ex.Kind);
        Assert.Contains("v1", ex.Message);
    }

    [Fact]
    public async Task PipeClient_RefusesRequestOver64KiB()
    {
        var ct = Timeout();
        var name = NewName();
        using var server = NewServer(name);
        using var client = new PipeClient(name, _ => true, connectTimeoutMs: 5000);

        var serving = Task.Run(async () =>
        {
            await server.WaitForConnectionAsync(ct);
            await ReadRequest(server, ct);
            await Frame.WriteAsync(server, Fixtures.Bytes("hello.response.json"), ct);
            // The oversized request is never sent: the client closes instead.
            Assert.Equal(0, await server.ReadAsync(new byte[1], ct));
        }, ct);

        var big = new SearchParams(new string('a', Frame.MaxRequest), "local", 8, false);
        var ex = await Assert.ThrowsAsync<CoreException>(() => client.CallAsync<SearchResponse>("search", big, ct));
        await serving;
        Assert.Equal(CoreErrorKind.Protocol, ex.Kind);
    }
}
