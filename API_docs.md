# API reference

## Base URLs

| Environment | Base URL |
|---|---|
| Production | `https://fractal-hash-backend.mousetail.nl` |
| Local dev | `http://localhost:8080` |

## Endpoints

| Method | Path | Purpose | Auth |
|---|---|---|---|
| `GET` | `/` | Home page | — |
| `GET` | `/ping` | Health check (`pong`) | — |
| `POST` | `/submit` | Fractal-hash scores → `scores.csv` | `Origin` |
| `POST` | `/travel-card-game-stats` | Travel card game run report → JSONL | `Origin` |
| `POST` | `/fact-suggestions` | Submit a family-tree fact suggestion | `Origin` |
| `GET` | `/fact-suggestions` | List fact suggestions for review | Bearer token |
| `POST` | `/20x20-stats` | Submit a `20 by 20` gameplay ping → JSONL | `Origin` |
| `GET` | `/20x20-stats` | List gameplay pings for analysis | Bearer token |

Browsers set the `Origin` header automatically; do not set it yourself. Allowed
origins: `https://mousetail.github.io`, `http://localhost:5173`,
`http://localhost:5174`. Any method/header is allowed and the preflight cache is
3600 s.

Error bodies are **plain text, not JSON** — use the status code as the reliable
signal.

---

## Fact suggestions

### `POST /fact-suggestions`

`Content-Type: application/json`.

| field | type | required | notes |
|---|---|---|---|
| `kind` | string | yes | `"new"` or `"edit"` |
| `person` | string | yes | person id, e.g. `isabel-zuniga`; ≤ 200 bytes |
| `person_name` | string | yes | display name for the reviewer; ≤ 200 bytes |
| `fact` | string | yes | proposed fact text; non-empty, ≤ 2000 bytes |
| `original_fact` | string | no | the fact being replaced (only for `kind == "edit"`), else `""` |
| `submitter` | string | no | sender's name; may be empty; ≤ 100 bytes |
| `fact_hash` | string | yes | anti-spam hash (see below) |

Length caps are in **UTF-8 bytes**. Unknown fields are ignored.

On success the response body is the stored record (JSON): the submitted fields
plus a server-assigned monotonic `id`, an RFC 3339 `receivedAt`, and
`status: "pending"`.

```json
{
  "id": 42,
  "receivedAt": "2026-12-21T20:14:03.123456+01:00",
  "kind": "new",
  "person": "isabel-zuniga",
  "person_name": "Isabel Zúñiga",
  "fact": "Hernando states Isabela snuck her way onto the ship.",
  "original_fact": "",
  "submitter": "",
  "status": "pending"
}
```

### Anti-spam hash

```
fact_hash = hex( sha256( SECRET + fact ) )
```

- `SECRET` = `ft-2026-9b1d7c4e5a6f8a2c`
- Concatenate secret and the exact `fact` string (no separator), UTF-8, SHA-256,
  hex-encode. Any hex case and surrounding whitespace is accepted.
- Test vector: `sha256("ft-2026-9b1d7c4e5a6f8a2c" + "hello")` =
  `9bcc6a2244376ee9f3c6d80abe9038374f3679cce4ac798b678c3b008af72071`.

This is a lightweight spam filter, not real security — the secret ships in the
public client bundle.

### `GET /fact-suggestions` (review only)

Requires the server's `FACT_SUGGESTIONS_TOKEN`:

```
Authorization: Bearer <FACT_SUGGESTIONS_TOKEN>
```

Missing/wrong token → `401`.

| param | default | notes |
|---|---|---|
| `cursor` | — | opaque; omit for the first page, else echo the previous `next_cursor` |
| `limit` | `100` | clamped to `1`–`500` |

Response (`200 OK`):

```json
{
  "submissions": [ { "id": 1, "...": "..." } ],
  "next_cursor": "1234",
  "has_more": true
}
```

- `submissions` — oldest-first array of stored records.
- `next_cursor` — opaque resume position, **always present**. Pass it back as
  `cursor`. A malformed cursor → `400`.
- `has_more` — `true` iff another request right now would return more records.
  **Loop on `has_more`, not on `next_cursor`.**

The cursor is the byte offset just after the last record, so it also works for
tailing: keep the last `next_cursor` and poll with it to get only new records
(an empty array with `has_more: false` means "nothing new yet").

---

## 20 by 20 gameplay stats

### `POST /20x20-stats`

`Content-Type: application/json`.

| field | type | required | notes |
|---|---|---|---|
| `playerId` | string | yes | random 32-char lowercase hex id; ≤ 64 bytes |
| `gitCommit` | string | yes | git commit the client was built from (e.g. a hash or `<commit>-dirty`); non-empty, ≤ 100 bytes |
| `mistakes` | integer | yes | non-negative; ≤ 1 000 000 |
| `dragsWithoutMerge` | integer | yes | non-negative; ≤ 1 000 000 |
| `searches` | integer | yes | non-negative; ≤ 1 000 000 |
| `recentSearches` | string[] | yes | at most 3 entries; each ≤ 200 bytes |
| `merges` | nested array | yes | groups of 2+ words; a string is a word, an array is a subgroup |

`merges` limits: nesting depth ≤ 20, total word leaves ≤ 400, each word
≤ 200 bytes. Unknown top-level fields are preserved.

```json
{
  "playerId": "9f2c1a7b4d8e0f3a6b9c2d5e8f1a4b7c",
  "mistakes": 3,
  "dragsWithoutMerge": 12,
  "searches": 5,
  "recentSearches": ["savant", "permit", "visa"],
  "merges": [["Permit", "Visa", ["Passport", "Diploma"]], ["Trees", "Bushes"]],
  "gitCommit": "9edc2cbc94f5c3ff10f0cc8c8c1b6fd8197b33dd"
}
```

On success the response body is the stored record plus a server-stamped
`receivedAt` (RFC 3339).

### `GET /20x20-stats` (analysis only)

Requires the server's `TWENTY_BY_TWENTY_TOKEN` as a bearer token (missing/wrong →
`401`). Same query parameters (`cursor`, `limit`), response shape, and cursor
semantics as `GET /fact-suggestions`:

```json
{
  "pings": [ { "playerId": "...", "...": "..." } ],
  "next_cursor": "1234",
  "has_more": true
}
```

---

## Limits & errors

- Max request body: **2 MB** (actix-web default). Real payloads are a few KB.
- **No rate limiting.** Accepted fact suggestions are also mirrored to a Discord
  webhook for the maintainer (fire-and-forget).

| status | meaning |
|---|---|
| `400` | validation failure, missing `Origin`, bad cursor, or malformed JSON |
| `401` | missing/invalid bearer token (list endpoints) |
| `403` | `Origin` present but not allowed (submit endpoints) |
| `500` | server-side error (I/O, serialization) |
