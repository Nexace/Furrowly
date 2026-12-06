using System.Text.Json;
using Community.PowerToys.Run.Plugin.Furrowly;

namespace Furrowly.Tests;

public class MappingTests
{
    // 2025-12-04 00:00:00 UTC, the fetched_at of the second fixture result.
    private const long Fetched = 1764806400;

    private static SearchResult Hit(string url, string title, string kind, string? provider = null, long? fetchedAt = null) =>
        new() { Url = url, Title = title, Origin = new Origin { Kind = kind, Provider = provider }, FetchedAt = fetchedAt };

    [Fact]
    public void Map_UsesProvenanceAndSkipsNonHttp()
    {
        var now = DateTimeOffset.FromUnixTimeSeconds(Fetched + 600);
        var response = new SearchResponse
        {
            Results =
            [
                Hit("https://tokio.rs/", "Tokio", "live", "duckduckgo"),
                Hit("javascript:alert(1)", "Script", "local"),
                Hit("file:///etc/passwd", "File", "local"),
                Hit("ftp://example.com/x", "Ftp", "local"),
                Hit("not a url", "Junk", "local"),
                Hit("http://example.com/a", "a‮b\nc", "local", null, Fetched),
                Hit("https://docs.rs/", "", "both", "brave", Fetched),
            ],
        };

        var results = Main.Map(response, now);

        Assert.Equal(3, results.Count);
        Assert.Equal("Tokio", results[0].Title);
        Assert.Equal("Live · DuckDuckGo · tokio.rs", results[0].SubTitle);
        Assert.Equal("a b c", results[1].Title); // control and bidi characters become spaces
        Assert.Equal("Cached · 10 min ago · example.com", results[1].SubTitle);
        Assert.Equal("docs.rs", results[2].Title); // a missing title falls back to the host
        Assert.Equal("Cached · 10 min ago · also on Brave · docs.rs", results[2].SubTitle);
        Assert.All(results, r => Assert.NotNull(r.Action));
    }

    [Fact]
    public void Map_DecodesFutureFixture()
    {
        using var doc = JsonDocument.Parse(Fixtures.Bytes("search.response.future.json"));
        var response = doc.RootElement.GetProperty("result").Deserialize<SearchResponse>(PipeClient.Json)!;
        var now = DateTimeOffset.FromUnixTimeSeconds(1764710400 + 10 * 86400);

        var results = Main.Map(response, now);

        Assert.Equal(4, results.Count);
        Assert.Equal("Live · DuckDuckGo · tokio.rs", results[0].SubTitle);
        Assert.Equal("Cached · 4 Dec 2025 · doc.rust-lang.org", results[1].SubTitle);
        Assert.Equal("Cached · 2 Dec 2025 · also on Brave · docs.rs", results[2].SubTitle);
        Assert.Equal("future · future.example.com", results[3].SubTitle); // an unknown origin kind reads as itself
    }

    [Theory]
    [InlineData(59, "just now")]
    [InlineData(60, "1 min ago")]
    [InlineData(3599, "59 min ago")]
    [InlineData(3600, "1 h ago")]
    [InlineData(86399, "23 h ago")]
    [InlineData(86400, "1 day ago")]
    [InlineData(172800, "2 days ago")]
    [InlineData(604800, "4 Dec 2025")]
    [InlineData(-5, "just now")]
    public void Labels_Retrieval(long age, string expected)
    {
        var now = DateTimeOffset.FromUnixTimeSeconds(Fetched + age);
        Assert.Equal(expected, Labels.Retrieval(Fetched, now));
    }

    [Fact]
    public void Labels_RetrievalWithoutTimeIsEmpty() =>
        Assert.Equal("", Labels.Retrieval(null, DateTimeOffset.UtcNow));
}
