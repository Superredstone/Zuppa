FROM rust:1-slim AS build
WORKDIR /src
COPY . .
# "nightly" or "release" (set by CI); empty for local image builds.
ARG ZUPPA_CHANNEL=
# Bake the commit in (no git in this image): resolve .git/HEAD by hand.
RUN h=$(cat .git/HEAD 2>/dev/null); case "$h" in "ref: "*) r=${h#ref: }; h=$(cat ".git/$r" 2>/dev/null || grep " $r\$" .git/packed-refs | cut -d' ' -f1);; esac; \
    ZUPPA_COMMIT=$h ZUPPA_CHANNEL=$ZUPPA_CHANNEL cargo build --release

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
