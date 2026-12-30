# fractal-hash-backend

A small [actix-web](https://actix.rs) server that stores submissions from several
of mousetail's static sites:

- <https://github.com/mousetail/fractal-hash>
- <https://github.com/mousetail/travel-deckbuilder/>
- <https://github.com/mousetail/funeral-for-the-sun-interactive-map>

`GET /` serves a small home page listing those projects.

## Quick start

```bash
cargo build
cargo test        # includes an end-to-end test against a mock webhook
cargo run         # binds 127.0.0.1:8080
```

Configuration is read from environment variables (see `.env.example`); the server
does not parse a `.env` file itself. For local dev:

```bash
set -a; . ./.env; set +a; cargo run
```

## Documentation

See **[API_docs.md](API_docs.md)** for endpoints, request/response formats, auth,
and error codes.
