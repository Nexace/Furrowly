import { Action, ActionPanel, Icon, List, open } from "@raycast/api";
import { useCallback, useEffect, useRef, useState } from "react";

import {
  CoreUnavailableError,
  call,
  type SearchResponse,
  type SearchResult,
} from "./core.ts";
import { badge, plainText, provenance, safeWebUrl } from "./labels.ts";

// Results are page-derived and untrusted: titles, subtitles and accessories are plain text, and a
// URL must pass the http/https allowlist before anything opens it.

type SearchParams = {
  mode: "local" | "hybrid";
  limit: number;
  record_history: boolean;
};

const LOCAL: SearchParams = { mode: "local", limit: 8, record_history: false };
const WEB: SearchParams = { mode: "hybrid", limit: 20, record_history: true };

export default function SearchFurrowly() {
  const [searchText, setSearchText] = useState("");
  const [query, setQuery] = useState("");
  const [results, setResults] = useState<SearchResult[]>([]);
  const [isLoading, setIsLoading] = useState(false);
  const [error, setError] = useState<Error | null>(null);
  const latestRequest = useRef(0);
  const debounce = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);

  const search = useCallback(async (text: string, params: SearchParams) => {
    const ticket = ++latestRequest.current;
    setIsLoading(true);
    try {
      const response = await call<SearchResponse>("search", {
        query: text,
        ...params,
      });
      if (ticket !== latestRequest.current) return;
      setResults(response.results ?? []);
      setError(null);
    } catch (cause) {
      if (ticket !== latestRequest.current) return;
      setResults([]);
      setError(cause instanceof Error ? cause : new Error(String(cause)));
    } finally {
      if (ticket === latestRequest.current) setIsLoading(false);
    }
  }, []);

  useEffect(() => {
    const text = searchText.trim();
    if (!text) {
      setQuery("");
      return;
    }
    const timer = setTimeout(() => setQuery(text), 250);
    debounce.current = timer;
    return () => clearTimeout(timer);
  }, [searchText]);

  useEffect(() => {
    if (!query) {
      latestRequest.current++;
      setResults([]);
      setError(null);
      setIsLoading(false);
      return;
    }
    void search(query, LOCAL);
  }, [query, search]);

  const searchWeb = useCallback(() => {
    const text = searchText.trim();
    if (!text) return;
    // Keep the pending local run from replacing the web results.
    clearTimeout(debounce.current);
    void search(text, WEB);
  }, [search, searchText]);

  const now = Math.floor(Date.now() / 1000);

  return (
    <List
      isLoading={isLoading}
      throttle
      searchText={searchText}
      onSearchTextChange={setSearchText}
      searchBarPlaceholder="Search your Furrowly index"
    >
      {results.map((result, index) => (
        <ResultItem
          key={`${result.url}-${index}`}
          result={result}
          now={now}
          onSearchWeb={searchWeb}
        />
      ))}
      <List.EmptyView
        title={emptyTitle(error, query)}
        description={
          error && !(error instanceof CoreUnavailableError)
            ? error.message
            : undefined
        }
        actions={
          <ActionPanel>
            {searchText.trim() ? (
              <Action
                title="Search the Web"
                icon={Icon.MagnifyingGlass}
                onAction={searchWeb}
              />
            ) : null}
          </ActionPanel>
        }
      />
    </List>
  );
}

function ResultItem({
  result,
  now,
  onSearchWeb,
}: {
  result: SearchResult;
  now: number;
  onSearchWeb: () => void;
}) {
  const url = safeWebUrl(result.url);
  if (!url) return null;

  const origin = result.origin ?? { kind: "unknown" };
  const tag = badge(origin);
  const accessories: List.Item.Accessory[] = [
    { text: provenance(origin, result.fetched_at, now) },
  ];
  if (tag) accessories.push({ tag });

  return (
    <List.Item
      icon={Icon.Globe}
      title={plainText(result.title) || url}
      subtitle={host(url)}
      accessories={accessories}
      actions={
        <ActionPanel>
          <Action.OpenInBrowser url={url} />
          <Action
            title="Read in Furrowly"
            icon={Icon.Book}
            onAction={() =>
              open(`furrowly://read?url=${encodeURIComponent(url)}`)
            }
          />
          <Action.CopyToClipboard title="Copy URL" content={url} />
          <ActionPanel.Section>
            <Action
              title="Search the Web"
              icon={Icon.MagnifyingGlass}
              shortcut={{ modifiers: ["cmd"], key: "enter" }}
              onAction={onSearchWeb}
            />
          </ActionPanel.Section>
        </ActionPanel>
      }
    />
  );
}

function host(url: string): string {
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

function emptyTitle(error: Error | null, query: string): string {
  if (error instanceof CoreUnavailableError)
    return "Furrowly core isn't running.";
  if (error) return "Something went wrong.";
  if (query) return `No results for “${plainText(query)}”`;
  return "Search your Furrowly index";
}
