# 05 — Concurrent web crawler

An async crawler with content extraction, deduplication and rate limiting.
Use a site you control. The example handles simple `Disallow` path prefixes
for the configured user agent and `*`. It omits advanced robots rules and
does not follow redirects. A missing robots file (404 or 410) allows
crawling. Other failures fetching the file block the origin.

- **Async worker pool** — N coroutines pulling URLs from a shared frontier
- **Per-host rate limiting** — token bucket per origin
- **robots.txt** parsing + caching
- **Content extraction** — title, text, outbound links
- **Deduplication** — content hash + URL canonicalisation
- **Retry with exponential backoff** + max-attempt cap + jitter
- **Sealed-union fetch outcomes**
- **Worker coordination** with `asyncio.gather`
- **Crawl report** projection

## Files

| File | Responsibility |
|---|---|
| `src/domain/ids.ty` | `newtype` IDs (`Url`, `Host`, `DocumentId`) |
| `src/runtime/config.ty` | `freeze let` crawl config + `comptime let` user-agent |
| `src/crawl/frontier.ty` | Async-safe priority frontier + seen-set |
| `src/net/ratelimit.ty` | Token-bucket rate limiter per host |
| `src/net/robots.ty` | robots.txt fetcher + matcher with caching |
| `src/net/fetcher.ty` | HTTP fetch with retry/backoff |
| `src/content/extract.ty` | HTML → title/text/links |
| `src/crawl/dedup.ty` | Content-hash deduplication |
| `src/crawl/crawler.ty` | Worker loop tying it all together |
| `src/content/report.ty` | Final stats projection |
| `src/main.ty` | CLI entry point |

## Features exercised

- `async def` + `await` everywhere; workers spawned with `go worker_loop(...) -> task`
- `newtype` for `Url`, `Host`, `DocumentId`, `ContentHash`
- `freeze let` config + `comptime let` user-agent
- Sealed-union fetch outcomes — `Fetched | NotModified | RobotsBlocked | RateLimited | TransientError | PermanentError` — fed through an explicit `match` in `_process_item`
- `Result[Document, ExtractError]` returned by the HTML extractor; the
  rest of the pipeline switches on the sealed union directly
- Per-host token-bucket rate limiter, in-flight-counter termination
  (no fixed-duration sleep races), robots.txt caching with per-host async lock
- `pub` markers throughout

## Running

In one terminal, serve a tiny local site with one disallowed link.

```bash
pages=$(mktemp -d)
printf '%s\n' '<a href="/blocked">private</a>' > "$pages/index.html"
printf '%s\n' 'User-agent: *' 'Disallow: /blocked' > "$pages/robots.txt"
python -m http.server 8765 --bind 127.0.0.1 --directory "$pages"
```

In another terminal, run the crawler from the repository root.

```bash
cd examples/apps/05-web-crawler
tyc sync
tyc check src/
tyc build
uv run --no-sync python build/main.py http://127.0.0.1:8765/ --max-pages 20
```

Expect one successful fetch and one robots block. The server log should
show requests for `/robots.txt` and `/` only. Stop the server with Ctrl+C.
