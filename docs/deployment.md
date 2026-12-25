# Deployment

Prebuilt images are on [GitHub Packages](https://github.com/Superredstone/Zuppa/pkgs/container/zuppa): `ghcr.io/superredstone/zuppa:nightly` (built on every push to `main`) or `ghcr.io/superredstone/zuppa:latest` (last release).

Mount downloads and library under one `/data` volume:

```yaml
services:
  zuppa:
    image: ghcr.io/superredstone/zuppa:latest
    environment:
      DATABASE_URL: postgres://zuppa:zuppa@db/zuppa
    volumes:
      - /path/to/data:/data
    ports: ["8080:8080"]
  db:
    image: postgres:17
    environment:
      POSTGRES_USER: zuppa
      POSTGRES_PASSWORD: zuppa
    volumes: [db:/var/lib/postgresql/data]
volumes:
  db:
```

> [!WARNING]
> Database migrations run at startup and can't be undone: an older version won't start on a database a newer one has upgraded. Back up Postgres before updating.

Download clients and Zuppa must see finished files at the same path, and Zuppa needs to own its data folder: see the note under [Quick start](../README.md#-quick-start).

## Reverse proxy

Raise the proxy's upload limit (nginx: `client_max_body_size`), as it applies to each uploaded song, and set `TRUST_PROXY=true` in Zuppa's environment so the addresses it shows start with `https://` (the proxy must send `X-Forwarded-Proto` and pass on the `Host` header).
