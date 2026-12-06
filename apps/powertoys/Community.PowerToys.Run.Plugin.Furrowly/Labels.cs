using System.Globalization;
using System.Text;

namespace Community.PowerToys.Run.Plugin.Furrowly;

/// <summary>Shared UI copy, mirroring <c>Labels.swift</c> and <c>crates/furrowly-http/src/labels.rs</c>.</summary>
public static class Labels
{
    /// <summary>`Live · Provider`, `Cached · date` or `Cached · date · also on Provider`. An unknown kind reads as the kind itself.</summary>
    public static string Provenance(Origin origin, long? fetchedAt, DateTimeOffset now)
    {
        switch (origin.Kind)
        {
            case "live":
                return origin.Provider is { } p ? $"Live · {ProviderName(p)}" : "Live";
            case "local":
                return string.Join(" · ", Cached(fetchedAt, now));
            case "both":
                var parts = Cached(fetchedAt, now);
                if (origin.Provider is { } q) parts.Add($"also on {ProviderName(q)}");
                return string.Join(" · ", parts);
            default:
                return origin.Kind;
        }
    }

    /// <summary>Age of a fetch time: "just now", "N min ago", "N h ago", "N days ago", then "12 Mar 2026". Empty if unknown or unformattable.</summary>
    public static string Retrieval(long? fetchedAt, DateTimeOffset now)
    {
        if (fetchedAt is not { } t) return "";
        long age;
        try { age = checked(now.ToUnixTimeSeconds() - t); }
        catch (OverflowException) { age = long.MaxValue; }

        const long minute = 60, hour = 60 * minute, day = 24 * hour;
        if (age < minute) return "just now";
        if (age < hour) return $"{age / minute} min ago";
        if (age < day) return $"{age / hour} h ago";
        if (age < 7 * day) return age / day == 1 ? "1 day ago" : $"{age / day} days ago";
        // shortcut: dates beyond year 9999 read as empty (the Rust core goes further), no real fetch time is that large.
        if (t < -62135596800L || t > 253402300799L) return "";
        return DateTimeOffset.FromUnixTimeSeconds(t).ToString("d MMM yyyy", CultureInfo.InvariantCulture);
    }

    /// <summary>The provider id as shown to the user; an id this build does not know is shown as it is.</summary>
    public static string ProviderName(string id) => id switch
    {
        "duckduckgo" => "DuckDuckGo",
        "searxng" => "SearXNG",
        "brave" => "Brave",
        "tavily" => "Tavily",
        _ => id,
    };

    /// <summary>
    /// Page-derived text is untrusted: keep it plain. Control, format (bidi override) and line
    /// characters become spaces, runs of spaces collapse, and the result is capped.
    /// </summary>
    public static string Clean(string? text, int max = 200)
    {
        if (string.IsNullOrEmpty(text)) return "";
        var sb = new StringBuilder(Math.Min(text.Length, max));
        var space = true; // true at the start drops leading spaces
        foreach (var rune in text.EnumerateRunes())
        {
            var cat = Rune.GetUnicodeCategory(rune);
            var blank = Rune.IsWhiteSpace(rune) || cat is UnicodeCategory.Control or UnicodeCategory.Format
                or UnicodeCategory.LineSeparator or UnicodeCategory.ParagraphSeparator or UnicodeCategory.OtherNotAssigned
                or UnicodeCategory.PrivateUse or UnicodeCategory.Surrogate;
            if (blank)
            {
                if (!space) sb.Append(' ');
                space = true;
            }
            else
            {
                sb.Append(rune.ToString());
                space = false;
            }
            if (sb.Length >= max) break;
        }
        return sb.ToString().TrimEnd();
    }

    private static List<string> Cached(long? fetchedAt, DateTimeOffset now)
    {
        var parts = new List<string> { "Cached" };
        var age = Retrieval(fetchedAt, now);
        if (fetchedAt is not null) parts.Add(age);
        return parts;
    }
}
