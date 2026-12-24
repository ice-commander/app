#!/bin/sh

set -e

rm -rf ./distr
mkdir -p ./distr

# Build the web control panel once on the host. The bundle is platform-independent
# JS/CSS that every platform binary embeds via include_bytes!("assets/webui/..."),
# so it must be regenerated BEFORE any cargo build. The docker builders (linux/win)
# and osx.sh pick it up from the mounted source tree.
echo "=== Building web UI (web-app) ==="
(cd src/web-app && npm install --no-audit --no-fund)
# A tree carried over from Windows loses the exec bit, and npm install does not restore it.
find src/web-app/node_modules -path '*/.bin/*' -type l -exec chmod +x {} +
npm run build-web-app

# Only the GTK application: the console and the webserver builds are not part of a release.
./builder/osx.sh
docker compose -f ./builder/ice-commander-builder.yml run --rm exe
docker compose -f ./builder/ice-commander-builder.yml run --rm zst
docker compose -f ./builder/ice-commander-builder.yml run --rm deb
docker compose -f ./builder/ice-commander-builder.yml run --rm rpm
docker compose -f ./builder/ice-commander-builder.yml run --rm apk

echo ""
echo "=== BUILD COMPLETED ==="
if [ -f "./distr/md5sums.txt" ]; then
    cat ./distr/md5sums.txt
fi
