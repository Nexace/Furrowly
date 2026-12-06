using System.Diagnostics;
using Wox.Plugin;

namespace Community.PowerToys.Run.Plugin.Furrowly;

/// <summary>PowerToys Run plugin: <c>fw &lt;query&gt;</c> searches the Furrowly core.</summary>
public class Main : IPlugin, IDelayedExecutionPlugin, IDisposable
{
    public static string PluginID => "6F1C2E0B8D4A4C7FA1B3E5D7C9F0A2B4";

    private const string Icon = "Images\\furrowly.png";
    private const int Limit = 8;

    private PipeClient? _client;

    public string Name => "Furrowly";

    public string Description => "Search your private Furrowly index and the web.";

    public void Init(PluginInitContext context) { }

    public List<Result> Query(Query query) => Query(query, false);

    /// <summary>Immediate pass: local index only, no history. Delayed pass: hybrid, recorded in history.</summary>
    public List<Result> Query(Query query, bool delayedExecution)
    {
        var text = query.Search?.Trim() ?? "";
        if (text.Length == 0) return [];

        var args = delayedExecution
            ? new SearchParams(text, "hybrid", Limit, true)
            : new SearchParams(text, "local", Limit, false);
        try
        {
            using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(delayedExecution ? 10 : 3));
            _client ??= PipeClient.ForCurrentUser();
            var client = _client;
            var response = Task.Run(() => client.CallAsync<SearchResponse>("search", args, cts.Token)).GetAwaiter().GetResult();
            return Map(response);
        }
        catch (CoreException e)
        {
            return [Failure(e.Message)];
        }
        catch (OperationCanceledException)
        {
            return [Failure(CoreException.Timeout().Message)];
        }
    }

    /// <summary>One result per http(s) hit. Everything from the page is shown as plain text.</summary>
    public static List<Result> Map(SearchResponse response, DateTimeOffset? now = null)
    {
        var at = now ?? DateTimeOffset.UtcNow;
        var results = new List<Result>();
        foreach (var hit in response.Results ?? [])
        {
            if (!Uri.TryCreate(hit.Url, UriKind.Absolute, out var uri)
                || (uri.Scheme != Uri.UriSchemeHttp && uri.Scheme != Uri.UriSchemeHttps)) continue;

            var host = Labels.Clean(uri.IdnHost); // punycode for IDN hosts, so lookalikes read as such
            var title = Labels.Clean(hit.Title);
            var url = uri.AbsoluteUri;
            results.Add(new Result
            {
                Title = title.Length > 0 ? title : host,
                SubTitle = $"{Labels.Provenance(hit.Origin ?? new Origin(), hit.FetchedAt, at)} · {host}",
                IcoPath = Icon,
                Action = _ => Open(url),
            });
        }
        return results;
    }

    public void Dispose()
    {
        _client?.Dispose();
        _client = null;
        GC.SuppressFinalize(this);
    }

    private static Result Failure(string message) => new() { Title = message, SubTitle = "Furrowly", IcoPath = Icon };

    private static bool Open(string url)
    {
        try
        {
            Process.Start(new ProcessStartInfo(url) { UseShellExecute = true })?.Dispose();
            return true;
        }
        catch (Exception e) when (e is System.ComponentModel.Win32Exception or InvalidOperationException)
        {
            return false;
        }
    }
}
