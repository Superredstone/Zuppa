# Contributing

## Development

```bash
docker compose -f docker-compose.yml -f docker-compose.dev.yml up --build
```

Zuppa rebuilds when `src`, `templates` or `migrations` change. Run the tests with `cargo test` (no database needed) and the linter with `cargo clippy`.

Also starts Prowlarr (`:9696`), qBittorrent (`:8090`) and slskd (`:5030`); logins `admin` / `zuppadev`. slskd needs a Soulseek account: set `SLSK_USERNAME` and `SLSK_PASSWORD` in your shell or `.env`.

See [architecture.md](architecture.md) for how the code is organized.

## Commit messages

Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/): `type(scope): summary`, e.g. `feat(auth): add login`, `fix(importer): keep seeding files`. Types: `feat`, `fix`, `docs`, `refactor`, `test`, `chore`, `build`, `ci`.

## AI disclosure

You can use AI tools to contribute, but say so in the pull request. Whatever the AI outputs is your full responsibility as the contributor, as if you had written it yourself.
