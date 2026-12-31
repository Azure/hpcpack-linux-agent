#!/bin/bash
# Builds the node agent and lays it out in build/ the way it is packaged:
#   build/hpcnodeagent           standalone agent, installed with setup.py
#   build/linuxnodeagent2016u1   Azure VM extension
# Given a version, also packs both into build/HPCPackLinuxAgent.<version>.nupkg.
set -euo pipefail
cd "$(dirname "$0")"

rm -rf build
agent=build/hpcnodeagent
extension=build/linuxnodeagent2016u1
mkdir -p $agent $extension/bin
docker build --output build/binaries .
for dir in $agent $extension/bin; do
	cp -r scripts/. build/binaries/. $dir/
	cp config/nodemanager.json $dir/nodemanager.json.sample
done
rm -r build/binaries
cp -r ../VMExtension/. ../WALinuxAgent/azurelinuxagent $extension/
find build -name __pycache__ -prune -exec rm -rf {} +

if [ $# -gt 0 ]; then
	dotnet pack HPCPackLinuxAgent.nuspec --version "$1" --output build
fi