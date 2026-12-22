using System.IO.Pipes;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;
using Microsoft.Win32.SafeHandles;

namespace Community.PowerToys.Run.Plugin.Furrowly;

public enum CoreErrorKind { Unavailable, OwnerMismatch, Incompatible, Timeout, Protocol, Rpc }

/// <summary>A failure talking to the core; <see cref="Exception.Message"/> is the text to show the user.</summary>
public sealed class CoreException(CoreErrorKind kind, string message) : Exception(message)
{
    public CoreErrorKind Kind { get; } = kind;

    public static CoreException Unavailable() => new(CoreErrorKind.Unavailable, "Furrowly core isn't running.");
    public static CoreException OwnerMismatch() => new(CoreErrorKind.OwnerMismatch, "Furrowly core is owned by another user.");
    public static CoreException Timeout() => new(CoreErrorKind.Timeout, "Furrowly core didn't answer in time.");
    public static CoreException Protocol() => new(CoreErrorKind.Protocol, "Furrowly core sent an unexpected response.");

    public static CoreException Incompatible(IReadOnlyList<int> supported) => new(CoreErrorKind.Incompatible,
        "This plugin needs Furrowly core API v1; the running core supports "
        + (supported.Count == 0 ? "another API version" : "v" + string.Join(", ", supported)) + ".");

    public static CoreException Rpc(int code, string? message) =>
        new(CoreErrorKind.Rpc, $"Furrowly core reported an error ({code}): {Labels.Clean(message, 512)}");
}

public sealed record SearchParams(string Query, string Mode, int Limit, bool RecordHistory);

public sealed class Origin
{
    public string Kind { get; set; } = "";
    public string? Provider { get; set; }
}

public sealed class SearchResult
{
    public string Url { get; set; } = "";
    public string Title { get; set; } = "";
    public string Snippet { get; set; } = "";
    public Origin Origin { get; set; } = new();
    public long? FetchedAt { get; set; }
    public string? Vote { get; set; }
}

public sealed class SearchResponse
{
    public List<SearchResult> Results { get; set; } = [];
    public List<string> Notices { get; set; } = [];
}

/// <summary>
/// Client for the Furrowly core's local API: length-prefixed JSON-RPC over the per-user named pipe.
/// One connection, opened on first use and after any loss; <c>hello</c> is repeated each time.
/// Calls are serialized, so one request is in flight at a time.
/// </summary>
public sealed class PipeClient : IDisposable
{
    internal static readonly JsonSerializerOptions Json = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
    };

    private const string ClientName = "furrowly-powertoys/1.2.0";

    private readonly string _pipeName;
    private readonly Func<PipeStream, bool> _ownerCheck;
    private readonly int _connectTimeoutMs;
    private readonly SemaphoreSlim _gate = new(1, 1);
    private NamedPipeClientStream? _stream;
    private int _nextId;

    /// <param name="ownerCheck">True if the server end of the connected pipe belongs to the current user.</param>
    public PipeClient(string pipeName, Func<PipeStream, bool> ownerCheck, int connectTimeoutMs = 300)
    {
        _pipeName = pipeName;
        _ownerCheck = ownerCheck;
        _connectTimeoutMs = connectTimeoutMs;
    }

    /// <summary>A client for <c>\\.\pipe\furrowly-core-&lt;current user SID&gt;-&lt;data_dir hash&gt;</c> that checks the server owner.</summary>
    public static PipeClient ForCurrentUser()
    {
        using var identity = WindowsIdentity.GetCurrent();
        var sid = identity.User ?? throw CoreException.Protocol();
        var dataDir = Environment.GetEnvironmentVariable("FURROWLY_DATA_DIR");
        if (string.IsNullOrWhiteSpace(dataDir))
        {
            dataDir = Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData),
                "furrowly", "furrowly", "data");
        }
        return new PipeClient($"furrowly-core-{sid.Value}-{DataDirHash(dataDir)}", ServerOwner.IsCurrentUser);
    }

    /// <summary>FNV-1a 64-bit hash of the normalized path, matching <c>furrowly_api::transport::dir_hash</c>.</summary>
    internal static string DataDirHash(string path)
    {
        var full = path;
        try { full = Path.GetFullPath(path); } catch (Exception) { }
        if (full.StartsWith(@"\\?\", StringComparison.Ordinal))
            full = full[4..];
        full = full.TrimEnd('\\', '/');
        ulong h = 0xcbf29ce484222325UL;
        foreach (var b in Encoding.UTF8.GetBytes(full))
        {
            var lower = b is >= (byte)'A' and <= (byte)'Z' ? (byte)(b + 32) : b;
            h ^= lower;
            h *= 0x00000100000001b3UL;
        }
        return h.ToString("x16");
    }

    public async Task<T> CallAsync<T>(string method, object @params, CancellationToken ct)
    {
        await _gate.WaitAsync(ct).ConfigureAwait(false);
        try
        {
            for (var attempt = 0; ; attempt++)
            {
                var reused = _stream is not null;
                try
                {
                    if (_stream is null) await ConnectAsync(ct).ConfigureAwait(false);
                    return await ExchangeAsync<T>(method, @params, ct).ConfigureAwait(false);
                }
                catch (IOException) when (reused && attempt == 0)
                {
                    Reset(); // the core idled out since the last call; try once on a new connection
                }
                catch (IOException)
                {
                    Reset();
                    throw CoreException.Unavailable();
                }
                catch (InvalidDataException)
                {
                    Reset();
                    throw CoreException.Protocol();
                }
                catch (JsonException)
                {
                    Reset();
                    throw CoreException.Protocol();
                }
                catch
                {
                    Reset(); // a cancelled or failed exchange leaves the stream out of step
                    throw;
                }
            }
        }
        finally
        {
            _gate.Release();
        }
    }

    public void Dispose()
    {
        Reset();
        _gate.Dispose();
    }

    private void Reset()
    {
        _stream?.Dispose();
        _stream = null;
    }

    private async Task ConnectAsync(CancellationToken ct)
    {
        // Identification: the server may learn who we are but cannot act as us.
        var stream = new NamedPipeClientStream(".", _pipeName, PipeDirection.InOut, PipeOptions.Asynchronous,
            System.Security.Principal.TokenImpersonationLevel.Identification);
        try
        {
            try { await stream.ConnectAsync(_connectTimeoutMs, ct).ConfigureAwait(false); }
            catch (Exception e) when (e is TimeoutException or IOException or UnauthorizedAccessException)
            {
                throw CoreException.Unavailable();
            }

            // Nothing is sent before the server end is known to be ours.
            if (!_ownerCheck(stream)) throw CoreException.OwnerMismatch();

            _stream = stream;
            _nextId = 1;
            var hello = await ExchangeAsync<JsonElement>("hello", new { client = ClientName, versions = new[] { 1 } }, ct)
                .ConfigureAwait(false);
            if (!hello.TryGetProperty("version", out var v) || v.ValueKind != JsonValueKind.Number
                || !v.TryGetInt32(out var version) || version != 1)
                throw CoreException.Incompatible([]);
        }
        catch
        {
            stream.Dispose();
            _stream = null;
            throw;
        }
    }

    private async Task<T> ExchangeAsync<T>(string method, object @params, CancellationToken ct)
    {
        var stream = _stream!;
        var id = _nextId++;
        var request = JsonSerializer.SerializeToUtf8Bytes(
            new { jsonrpc = "2.0", id, method, @params }, Json);
        if (request.Length > Frame.MaxRequest) throw CoreException.Protocol();

        await Frame.WriteAsync(stream, request, ct).ConfigureAwait(false);
        var response = await Frame.ReadAsync(stream, Frame.MaxResponse, ct).ConfigureAwait(false);

        using var doc = JsonDocument.Parse(response);
        var root = doc.RootElement;
        if (root.ValueKind != JsonValueKind.Object) throw CoreException.Protocol();

        var hasError = root.TryGetProperty("error", out var error) && error.ValueKind == JsonValueKind.Object;
        var gotId = root.TryGetProperty("id", out var idElement) && idElement.TryGetInt32(out var n) ? n : -1;
        // id 0 is the core's own id for errors it cannot tie to a request.
        if (gotId != id && !(hasError && gotId == 0)) throw CoreException.Protocol();

        if (hasError)
        {
            var code = error.TryGetProperty("code", out var c) && c.TryGetInt32(out var ci) ? ci : 0;
            if (code == -32001)
            {
                var supported = new List<int>();
                if (error.TryGetProperty("data", out var data) && data.ValueKind == JsonValueKind.Object
                    && data.TryGetProperty("supported", out var list) && list.ValueKind == JsonValueKind.Array)
                    foreach (var item in list.EnumerateArray())
                        if (item.TryGetInt32(out var s) && s >= 0) supported.Add(s);
                throw CoreException.Incompatible(supported);
            }
            var message = error.TryGetProperty("message", out var m) && m.ValueKind == JsonValueKind.String ? m.GetString() : null;
            throw CoreException.Rpc(code, message);
        }

        if (!root.TryGetProperty("result", out var result)) throw CoreException.Protocol();
        return result.Deserialize<T>(Json) ?? throw CoreException.Protocol();
    }
}

/// <summary>Owner check for the server end of a client pipe.</summary>
internal static class ServerOwner
{
    private const uint ProcessQueryLimitedInformation = 0x1000;
    private const uint TokenQuery = 0x8;
    private const int TokenUser = 1;

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetNamedPipeServerProcessId(SafePipeHandle pipe, out uint processId);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr OpenProcess(uint access, bool inheritHandle, uint processId);

    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);

    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool GetTokenInformation(IntPtr token, int infoClass, IntPtr buffer, int length, out int returned);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(IntPtr handle);

    /// <summary>
    /// True only if the process serving the pipe runs as the current user. Any failure (for example
    /// no access to the process) counts as a mismatch.
    /// </summary>
    public static bool IsCurrentUser(PipeStream pipe)
    {
        IntPtr process = IntPtr.Zero, token = IntPtr.Zero, buffer = IntPtr.Zero;
        try
        {
            if (!GetNamedPipeServerProcessId(pipe.SafePipeHandle, out var pid)) return false;
            process = OpenProcess(ProcessQueryLimitedInformation, false, pid);
            if (process == IntPtr.Zero) return false;
            if (!OpenProcessToken(process, TokenQuery, out token)) return false;

            GetTokenInformation(token, TokenUser, IntPtr.Zero, 0, out var size); // fails; fills the size
            if (size <= 0) return false;
            buffer = Marshal.AllocHGlobal(size);
            if (!GetTokenInformation(token, TokenUser, buffer, size, out _)) return false;

            // TOKEN_USER starts with SID_AND_ATTRIBUTES, whose first field is the SID pointer.
            var owner = new SecurityIdentifier(Marshal.ReadIntPtr(buffer));
            using var current = WindowsIdentity.GetCurrent();
            return current.User is not null && owner.Equals(current.User);
        }
        catch (Exception e) when (e is ArgumentException or InvalidOperationException or IOException)
        {
            return false;
        }
        finally
        {
            if (buffer != IntPtr.Zero) Marshal.FreeHGlobal(buffer);
            if (token != IntPtr.Zero) CloseHandle(token);
            if (process != IntPtr.Zero) CloseHandle(process);
        }
    }
}
