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
| `GET` | `/20x20-stats/category-medians` | Median category completion merge counts | — |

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
| `playerId` | string | yes | random 32-char lowercase hex id; non-empty, ≤ 64 bytes |
| `gitCommit` | string | yes | git commit the client was built from (e.g. a hash or `<commit>-dirty`); non-empty, ≤ 100 bytes |
| `mistakes` | integer | yes | non-negative; ≤ 1 000 000 |
| `dragsWithoutMerge` | integer | yes | non-negative; ≤ 1 000 000 |
| `searches` | integer | yes | non-negative; ≤ 1 000 000 |
| `partialSearches` | integer | yes | non-negative; ≤ 1 000 000 |
| `customCategoryNames` | integer | yes | non-negative; ≤ 1 000 000 |
| `centerUses` | integer | yes | non-negative; ≤ 1 000 000 |
| `shuffleUses` | integer | yes | non-negative; ≤ 1 000 000 |
| `duckduckgoLookups` | integer | yes | non-negative; ≤ 1 000 000 |
| `wikipediaLookups` | integer | yes | non-negative; ≤ 1 000 000 |
| `colorChanges` | integer | yes | non-negative; ≤ 1 000 000 |
| `categoryNames` | object | yes | map `categoryId` → `string \| string[]`; see below |
| `recentSearches` | string[] | yes | at most 3 entries; each ≤ 200 bytes |
| `recentMistakes` | object[] | yes | at most 10 entries; see below |
| `merges` | nested array | yes | groups; a string is a word, a number is a reference, an array is a subgroup |
| `mergeBaseCursor` | string | **no** | present only when `merges` is compressed; the cursor of the base ping |

All fields except `mergeBaseCursor` are required. A missing required field is a
`400` with a plain-text body. Unknown top-level fields are preserved.

**`categoryNames`** — only categories whose custom names changed since the last
ping are included, so the payload stays small. Each key is a category id; each
value is:

- a **string** when the category has exactly one named group, or
- an **array of strings** when several disjoint groups of the same category carry
  names (order is the board order), or
- an **empty array** when the category's name was cleared.

Limits: at most 400 keys; each key and each name ≤ 200 bytes.

**`recentMistakes`** — rejected merges since the last ping, newest first, capped
at 10. Each entry:

| field | type | required | notes |
|---|---|---|---|
| `draggedCategory` | string | yes | category **id** of the dragged bubble; ≤ 200 bytes |
| `targetCategory` | string | yes | category **id** of the target bubble; ≤ 200 bytes |
| `draggedWords` | string[] | yes | words in the dragged bubble, in merge order; ≤ 400 entries, each ≤ 200 bytes |
| `targetWords` | string[] | yes | words in the target bubble, in merge order; ≤ 400 entries, each ≤ 200 bytes |

`draggedCategory` and `targetCategory` must be the stable `id` of an enabled
category in the `categories.yaml` at the ping's `gitCommit` (not the display
`name`, which can change). The backend fetches that config and rejects the ping
with a `400` if either id is unknown. When the config cannot be fetched — an
invalid/dirty commit or a failed request — the ids cannot be checked and the
ping is accepted.

**`merges`** — each element is a group of 2+ words. A string is a word; an array
is a subgroup; a **number is a reference** to a top-level group of the base ping
(see *Compressed merges* below). Limits: nesting depth ≤ 20, total word leaves
≤ 400, each word ≤ 200 bytes. A reference does **not** count as a leaf.

```json
{
  "playerId": "9f2c1a7b4d8e0f3a6b9c2d5e8f1a4b7c",
  "gitCommit": "9edc2cbc94f5c3ff10f0cc8c8c1b6fd8197b33dd",
  "mistakes": 3,
  "dragsWithoutMerge": 12,
  "searches": 5,
  "partialSearches": 2,
  "customCategoryNames": 1,
  "centerUses": 0,
  "shuffleUses": 4,
  "duckduckgoLookups": 1,
  "wikipediaLookups": 0,
  "colorChanges": 2,
  "categoryNames": { "animals": "Pets", "food": ["Fruit", "Veg"] },
  "recentSearches": ["savant", "permit", "visa"],
  "recentMistakes": [
    {
      "draggedCategory": "animals",
      "targetCategory": "food",
      "draggedWords": ["Cat", "Dog"],
      "targetWords": ["Apple"]
    }
  ],
  "merges": [["Permit", "Visa", ["Passport", "Diploma"]], ["Trees", "Bushes"]]
}
```

On success the response body is the stored record plus a server-stamped
`receivedAt` (RFC 3339) and a top-level `cursor` string — the byte offset where
the stored line **begins**. The same `cursor` is written into the stored line, so
the JSONL file is self-describing: `seek(cursor)` lands on the record, and a
reader can match records by `cursor` without tracking offsets itself. The client
keeps this cursor and sends it back as `mergeBaseCursor` on its next, compressed
ping.

```json
{
  "playerId": "9f2c1a7b4d8e0f3a6b9c2d5e8f1a4b7c",
  "gitCommit": "9edc2cbc94f5c3ff10f0cc8c8c1b6fd8197b33dd",
  "mistakes": 3,
  "dragsWithoutMerge": 12,
  "searches": 5,
  "partialSearches": 2,
  "customCategoryNames": 1,
  "centerUses": 0,
  "shuffleUses": 4,
  "duckduckgoLookups": 1,
  "wikipediaLookups": 0,
  "colorChanges": 2,
  "categoryNames": { "animals": "Pets", "food": ["Fruit", "Veg"] },
  "recentSearches": ["savant", "permit", "visa"],
  "recentMistakes": [
    {
      "draggedCategory": "animals",
      "targetCategory": "food",
      "draggedWords": ["Cat", "Dog"],
      "targetWords": ["Apple"]
    }
  ],
  "merges": [["Permit", "Visa", ["Passport", "Diploma"]], ["Trees", "Bushes"]],
  "receivedAt": "2026-12-30T20:14:03.123456+01:00",
  "cursor": "1234"
}
```

### Compressed merges

A player who pings often resends almost the same board every time, so the client
compresses `merges` against its previous ping. Every **top-level** group of that
previous ping is numbered (`0` is the first group, `1` the second, and so on). In
the new ping, a number refers to one of those groups and is **splatted**: the
referenced group's elements are inserted in place. A bare number can therefore
stand for a run of words, and a one-element list can stand for a nested group.

| Previous ping | Compressed version | Expands to (new ping) |
|---|---|---|
| `[["Alpha"]]` | `[[0]]` | `[["Alpha"]]` |
| `[["Alpha"]]` | `[[0, "Beta"]]` | `[["Alpha", "Beta"]]` |
| `[["Alpha", "Gamma"]]` | `[["Beta", [0]]]` | `[["Beta", ["Alpha", "Gamma"]]]` |
| `[["Alpha"], ["Beta"]]` | `[[0, 1]]` | `[["Alpha", "Beta"]]` |

Rules:

- A reference must be a non-negative integer `< 400` (the reference cap). Floats
  and negatives are rejected.
- A reference does **not** count as a leaf; it stands for a whole group of the
  base ping, whose leaves were already validated when that ping was stored. Depth
  still applies to the reference node itself.
- A compressed ping **must** carry `mergeBaseCursor` (≤ 32 bytes), the cursor the
  backend returned from the base ping's submit (the start byte offset of that
  ping's line). The backend seeks to that offset, reads the line, and checks that
  every reference is in range for that ping's top-level groups; otherwise it
  returns `400`.
- The backend stores `merges` as raw JSON and does **not** decompress it. The
  analysis dashboard decompresses, resolving references against the ping at
  `mergeBaseCursor` — **not** the latest ping by `playerId` (two tabs can share a
  player id). Because the cursor is the record's start offset, the dashboard can
  either `seek(mergeBaseCursor)` or filter `pings` for `ping.cursor ==
  mergeBaseCursor`; both give the same record.

### `GET /20x20-stats` (analysis only)

Requires the server's `TWENTY_BY_TWENTY_TOKEN` as a bearer token (missing/wrong →
`401`). Same query parameters (`cursor`, `limit`), response shape, and cursor
semantics as `GET /fact-suggestions`. Each ping carries its own `cursor` (the
start byte offset of its line, the same value submit returned for it):

```json
{
  "pings": [ { "cursor": "1234", "playerId": "...", "...": "..." } ],
  "next_cursor": "5678",
  "has_more": true
}
```

- `pings[i].cursor` — the start byte offset of that ping's line. Use it to
  resolve a ping's `mergeBaseCursor` to the exact base ping (match
  `ping.cursor == mergeBaseCursor`).
- `next_cursor` — the resume position (the byte offset just after the last
  returned line), unchanged.

### `GET /20x20-stats/category-medians` (public)

Public, read-only aggregate used by the win-screen timeline. No auth and no
query parameters. Returns how many merge attempts the median player needed to
complete each category, where a merge attempt is one successful merge or one
rejected merge (mistake).

```json
{
  "categories": {
    "travel": { "medianMerges": 52, "completedPlayers": 42, "sampleSize": 57 },
    "food": { "medianMerges": 118, "completedPlayers": 38, "sampleSize": 55 }
  }
}
```

| field | type | meaning |
|---|---|---|
| `categories` | object | keyed by category id; categories with no completer are omitted |
| `medianMerges` | number | selection-bias-compensated median merge count from an actual completer, `>= 0` |
| `completedPlayers` | integer | distinct players who completed the category |
| `sampleSize` | integer | adjusted sample size for the category: completers count fully, eligible non-completers who tried the category count half |

Only players who completed at least one category are eligible. A non-completer
counts toward a category's sample only if they actually tried it (merged at
least two of its words), and then only as half a sample; this keeps players who
never saw a category out of its statistics. The median is always selected from
an actual completer's value (never an imputed player). If no samples exist the
response is `{ "categories": {} }`.

The backend infers completion events from the stored `merges` snapshots and
fetches `src/data/categories.yaml` from
`mousetail/connections-extreme` at each ping's `gitCommit`. Pings with an
invalid/dirty commit or an unfetchable config are skipped for this analysis.
The JSONL file is scanned incrementally; only newly appended complete lines are
read after the first request.

---

## Limits & errors

- Max request body: **2 MB** (actix-web default). Real payloads are a few KB.
- **No rate limiting.** Accepted fact suggestions are also mirrored to a Discord
  webhook for the maintainer (fire-and-forget).
- Appends to the JSONL files are serialized server-side, so two concurrent
  submits cannot interleave their writes or collide on a `cursor`.

| status | meaning |
|---|---|
| `400` | validation failure, missing `Origin`, bad cursor, or malformed JSON |
| `401` | missing/invalid bearer token (list endpoints) |
| `403` | `Origin` present but not allowed (submit endpoints) |
| `500` | server-side error (I/O, serialization) |
