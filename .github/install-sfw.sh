#!/usr/bin/env bash
# Puts Socket Firewall on the PATH of a GitHub runner. sfw checks every dependency before
# it is downloaded. Socket stops supporting old versions after a while: for a newer one,
# change the version and both checksums.
set -euo pipefail

version=1.16.1
case "$(uname -sm)" in
  "Darwin arm64")
    file=sfw-free-macos-arm64
    sum=13df606a3eb5ca277f4bd7edd59f68f030c401d305c35e7ebf4a49df9c46bd57
    ;;
  "Linux x86_64")
    file=sfw-free-linux-x86_64
    sum=302353af088475ef0aa85afaffe67ef42bd564c437208c92c6a753bc3c4c901d
    ;;
  *)
    echo "::error::No checksum of sfw is known for $(uname -sm)"
    exit 1
    ;;
esac

mkdir -p "$RUNNER_TEMP/sfw"
curl -fsSL --retry 5 --retry-delay 15 --retry-all-errors -o "$RUNNER_TEMP/sfw/sfw" \
  "https://github.com/SocketDev/sfw-free/releases/download/v$version/$file"
echo "$sum  $RUNNER_TEMP/sfw/sfw" | shasum -a 256 -c -
chmod +x "$RUNNER_TEMP/sfw/sfw"
echo "$RUNNER_TEMP/sfw" >> "$GITHUB_PATH"
