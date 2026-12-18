#!/bin/sh
# Dev only: writes a qBittorrent config with a known Web UI login (admin / zuppadev) before first start.
set -eu
CONF=/config/qBittorrent/qBittorrent.conf
[ -f "$CONF" ] && { echo "qbittorrent already configured"; exit 0; }
mkdir -p "$(dirname "$CONF")"
cat > "$CONF" <<'C'
[LegalNotice]
Accepted=true

[BitTorrent]
Session\DefaultSavePath=/data/downloads
Session\TempPath=/data/downloads/incomplete

[Preferences]
WebUI\Port=8090
WebUI\Username=admin
WebUI\Password_PBKDF2="@ByteArray(y5b2L7+JGylGR+tXFkftHg==:BOzd/MrpkCSWcf4cg07zslsd9WhrjY5OU19N2cPX9q22SYNtaOObtixwXL5Er8xS1G6gERM31DBWRqaeZH2g0A==)"
WebUI\HostHeaderValidation=false
C
chown -R 1000:1000 /config
