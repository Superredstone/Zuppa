#!/bin/sh
# Dev only: adds the public Internet Archive indexer to a fresh Prowlarr so Zuppa has a Torznab feed (id 1) to test against.
set -eu
apk add --no-cache curl jq >/dev/null
P=http://prowlarr:9696
H="X-Api-Key: $PROWLARR_API_KEY"
until curl -sf -H "$H" "$P/api/v1/system/status" >/dev/null; do sleep 2; done
if [ "$(curl -sf -H "$H" "$P/api/v1/indexer" | jq length)" != 0 ]; then
  echo "prowlarr already has indexers"; exit 0
fi
curl -sf -H "$H" "$P/api/v1/indexer/schema" \
  | jq '.[] | select(.definitionName == "internetarchive") | .enable = true | .appProfileId = 1 | .name = "Internet Archive"' \
  | curl -sf -X POST -H "$H" -H "Content-Type: application/json" --data @- "$P/api/v1/indexer" | jq '{id, name}'
