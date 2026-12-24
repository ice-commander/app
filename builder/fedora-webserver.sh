#!/bin/bash
set -e

cd /home/builder/workdir

VERSION=$(node -p "require('./package.json').version")


echo "--- Starting Fedora build (webserver) ---"
echo "Rust version: $(rustc --version)"

export CARGO_TARGET_DIR="/home/builder/workdir/bin/distr/rpm/target"
export CARGO_HOME="/home/builder/workdir/bin/distr/cargo-home-shared"
export IC_APP_TYPE=webserver IC_BUILD_TYPE=rpm

cargo build -p webserver-app --release

mkdir -p ./bin/webserver-app/release/
cp $CARGO_TARGET_DIR/release/ice-webserver ./bin/webserver-app/release/ice-webserver

rm -rf $CARGO_TARGET_DIR/generate-rpm
cd ./src/webserver-app
cargo generate-rpm -s "version = \"$VERSION\""
cd ../../

cp $CARGO_TARGET_DIR/generate-rpm/*.rpm ./distr


FILE=$(ls -t distr/ice-commander-webserver*.rpm | head -n 1)
echo "$(md5sum "$FILE" | awk '{print $1}') [WEBSERVER-RPM] $(basename "$FILE")" >> distr/md5sums.txt

exit 0
