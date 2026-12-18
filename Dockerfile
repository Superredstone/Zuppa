FROM rust:1-slim AS build
WORKDIR /src
COPY . .
RUN cargo build --release

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libchromaprint-tools && rm -rf /var/lib/apt/lists/* \
    && useradd --system zuppa
COPY --from=build /src/target/release/zuppa /usr/local/bin/zuppa
COPY static /app/static
WORKDIR /app
USER zuppa
EXPOSE 8080
HEALTHCHECK CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8080 && printf 'GET /health HTTP/1.0\\r\\n\\r\\n' >&3 && grep -q ' 200 ' <&3"]
CMD ["zuppa"]
