/// Shared UI copy, mirroring `apps/macos/FurrowlyKit/Sources/FurrowlyKit/Labels.swift`
/// and `crates/furrowly-http/src/labels.rs`.
///
/// `now` and `fetchedAt` are unix seconds. Dates format in UTC so the label matches the core
/// in every time zone.

export interface Origin {
  kind: string;
  provider?: string;
}

const PROVIDERS: Record<string, string> = {
  duckduckgo: "DuckDuckGo",
  searxng: "SearXNG",
  brave: "Brave",
  tavily: "Tavily",
};

const MONTHS = [
  "Jan",
  "Feb",
  "Mar",
  "Apr",
  "May",
  "Jun",
  "Jul",
  "Aug",
  "Sep",
  "Oct",
  "Nov",
  "Dec",
];

const MINUTE = 60;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

/** `Live · <Provider>`, `Cached · <date>` or `Cached · <date> · also on <Provider>`. */
export function provenance(
  origin: Origin,
  fetchedAt: number | null | undefined,
  now: number,
): string {
  switch (origin.kind) {
    case "live":
      return `Live · ${providerName(origin.provider)}`;
    case "local":
      return parts(["Cached"], fetchedAt, now).join(" · ");
    case "both":
      return [
        ...parts(["Cached"], fetchedAt, now),
        `also on ${providerName(origin.provider)}`,
      ].join(" · ");
    default:
      return origin.kind;
  }
}

/** `Live` for live-only, `Cached` for the index; an unknown kind has no badge. */
export function badge(origin: Origin): string {
  switch (origin.kind) {
    case "live":
      return "Live";
    case "local":
    case "both":
      return "Cached";
    default:
      return "";
  }
}

/** Age of a fetch time: "just now", "N min ago", "N h ago", "N days ago", then "12 Mar 2026". */
export function retrieval(
  fetchedAt: number | null | undefined,
  now: number,
): string {
  if (fetchedAt == null || !Number.isFinite(fetchedAt)) return "";

  const age = Math.max(0, now - fetchedAt);
  if (age < MINUTE) return "just now";
  if (age < HOUR) return `${Math.floor(age / MINUTE)} min ago`;
  if (age < DAY) return `${Math.floor(age / HOUR)} h ago`;
  if (age < 7 * DAY) {
    const days = Math.floor(age / DAY);
    return days === 1 ? "1 day ago" : `${days} days ago`;
  }
  return formattedDate(fetchedAt);
}

/** Page-derived text is untrusted: flatten it to one plain line for display. */
export function plainText(value: string): string {
  let out = "";
  for (const char of value) {
    const code = char.codePointAt(0) ?? 0;
    out += code < 0x20 || code === 0x7f ? " " : char;
  }
  return out.replace(/\s+/g, " ").trim();
}

/** Only web URLs may be opened; page-derived links can carry anything else. */
export function safeWebUrl(value: string): string | undefined {
  try {
    const url = new URL(value);
    return url.protocol === "http:" || url.protocol === "https:"
      ? value
      : undefined;
  } catch {
    return undefined;
  }
}

function parts(
  leading: string[],
  fetchedAt: number | null | undefined,
  now: number,
): string[] {
  const label = retrieval(fetchedAt, now);
  return label ? [...leading, label] : leading;
}

function providerName(provider: string | undefined): string {
  if (!provider) return "Unknown";
  return PROVIDERS[provider] ?? provider;
}

/** Outside chrono's representable range the Rust formatter returns "". */
function formattedDate(fetchedAt: number): string {
  if (fetchedAt <= -8_300_000_000_000 || fetchedAt >= 8_300_000_000_000)
    return "";
  const date = new Date(fetchedAt * 1000);
  if (Number.isNaN(date.getTime())) return "";
  return `${date.getUTCDate()} ${MONTHS[date.getUTCMonth()]} ${date.getUTCFullYear()}`;
}
