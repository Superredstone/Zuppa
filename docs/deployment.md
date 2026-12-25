# Deployment

Prebuilt images are on [GitHub Packages](https://github.com/Superredstone/Zuppa/pkgs/container/zuppa): `ghcr.io/superredstone/zuppa:nightly` (built on every push to `main`) or `ghcr.io/superredstone/zuppa:latest` (last release). To stay on one version, use its number, e.g. `:1.0.0`. Images are for amd64 (x86-64) only.

Mount downloads and library under one `/data` volume:

```yaml
services:
  zuppa:
    image: ghcr.io/superredstone/zuppa:latest
    # Same user as your download client; /path/to/data must belong to it.
    user: "${PUID:-1000}:${PGID:-1000}"
    environment:
      DATABASE_URL: postgres://zuppa:zuppa@db/zuppa
    volumes:
      - /path/to/data:/data
    ports: ["8080:8080"]
    depends_on:
      db: { condition: service_healthy }
    restart: unless-stopped
  db:
    image: postgres:17
    environment:
      POSTGRES_USER: zuppa
      POSTGRES_PASSWORD: zuppa
    volumes: [db:/var/lib/postgresql/data]
    healthcheck:
      test: ["CMD", "pg_isready", "-U", "zuppa"]
      interval: 5s
    restart: unless-stopped
volumes:
  db:
```

> [!WARNING]
> Database migrations run at startup and can't be undone: an older version won't start on a database a newer one has upgraded. Back up Postgres before updating.

Download clients and Zuppa must see finished files at the same path, and Zuppa needs to own its data folder: see the note under [Quick start](../README.md#-quick-start).

## Backup and restore

Back up the database (settings, artists, history; not the music files):

```bash
docker compose exec -T db pg_dump -U zuppa -Fc zuppa > zuppa.dump
```

Restore it. This replaces everything in the current database:

```bash
docker compose stop zuppa
docker compose exec -T db dropdb -U zuppa --if-exists zuppa
docker compose exec -T db createdb -U zuppa zuppa
docker compose exec -T db pg_restore -U zuppa -d zuppa --exit-on-error < zuppa.dump
docker compose start zuppa
```

To go back to an older version, restore a backup made with that version and set its number as the image tag before starting Zuppa (`docker compose up -d`).

## Reverse proxy

Raise the proxy's upload limit (nginx: `client_max_body_size`), as it applies to each uploaded song, and set `TRUST_PROXY=true` in Zuppa's environment so the addresses it shows start with `https://` (the proxy must send `X-Forwarded-Proto` and pass on the `Host` header).
