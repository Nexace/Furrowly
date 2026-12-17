using System.Diagnostics;
using Wox.Plugin;

namespace Community.PowerToys.Run.Plugin.Furrowly;

/// <summary>PowerToys Run plugin: <c>fw &lt;query&gt;</c> searches the Furrowly core.</summary>
public class Main : IPlugin, IDelayedExecutionPlugin, IDisposable
{
    public static string PluginID => "6F1C2E0B8D4A4C7FA1B3E5D7C9F0A2B4";

    private const string Icon = "Images\\furrowly.png";
    private const int Limit = 8;

    private readonly object _clientLock = new();
    private PipeClient? _client;

    public string Name => "Furrowly";

    public string Description => "Search your private Furrowly index and the web.";

    public void Init(PluginInitContext context) { }

    public List<Result> Query(Query query) => Query(query, false);

    /// <summary>
    /// Both passes search the local index only, with no history, so partial typing never reaches a web provider.
    /// The web is one explicit result: it opens the app with the query filled in, and the user submits it.
    /// </summary>
    public List<Result> Query(Query query, bool delayedExecution)
    {
        var text = query.Search?.Trim() ?? "";
        if (text.Length == 0) return [];

        var args = new SearchParams(text, "local", Limit, false);
        try
        {
            using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(3));
            PipeClient client;
            lock (_clientLock)
            {
                client = _client ??= PipeClient.ForCurrentUser();
            }
            var response = Task.Run(() => client.CallAsync<SearchResponse>("search", args, cts.Token)).GetAwaiter().GetResult();
            var results = Map(response);
            results.Add(WebResult(text));
            return results;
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

    /// <summary>"Search the web" for the query: the app's link only fills its search box.</summary>
    public static Result WebResult(string text)
    {
        var link = "furrowly://search?q=" + Uri.EscapeDataString(text);
        return new Result
        {
            Title = $"Search the web for \"{Labels.Clean(text)}\"",
            SubTitle = "Opens Furrowly with this query; press Enter there to search",
            IcoPath = Icon,
            Action = _ => Open(link),
        };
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
        lock (_clientLock)
        {
            _client?.Dispose();
            _client = null;
        }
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
