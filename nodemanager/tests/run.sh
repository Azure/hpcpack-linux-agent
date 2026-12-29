#!/bin/bash
# Tests build/ in containers: tests/run.sh [image...]
set -euo pipefail
cd "$(dirname "$0")/.."

images=("$@")
[ $# -gt 0 ] || images=(ubuntu:20.04 ubuntu:22.04 ubuntu:24.04 debian:12 almalinux:8 almalinux:9 opensuse/leap:15)

run() {
	# The volume is for the nested Docker daemon, which cannot use the overlay file system of a container.
	docker run --rm --privileged --cgroupns=private -v /var/lib/docker -v "$PWD:/src:ro" "$@"
}

for image in "${images[@]}"; do
	echo "=== $image"
	case $image in
		ubuntu:24.04) install='apt-get update -qq && apt-get install -y -qq docker.io iproute2 openssl procps python3 sudo' ;;
		ubuntu:* | debian:*) install='apt-get update -qq && apt-get install -y -qq iproute2 openssl procps python3 sudo' ;;
		opensuse/*) install='zypper -q -n install gawk iproute2 openssl procps python3 shadow sudo util-linux' ;;
		*) install='dnf install -y -q iproute openssl passwd procps-ng python3 sudo util-linux' ;;
	esac
	tag=hpcagent-test:${image//[:\/]/-}
	printf 'FROM %s\nRUN %s\n' "$image" "$install" | docker build -q -t "$tag" - >/dev/null
	run "$tag" python3 /src/tests/integration.py /src/build/hpcnodeagent
	run "$tag" python3 /src/tests/installers.py /src/build
done