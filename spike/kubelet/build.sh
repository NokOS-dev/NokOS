#!/usr/bin/env bash
# WBS 3.3 spike (#94): build kubelet without cgo and measure it.
# Throwaway branch only; runs inside the builder (`cargo xtask builder run`).
set -euo pipefail

GO_VERSION=1.26.11
GO_SHA256=9849f4e04ee35303714e34fbc3ac8ab44ea3e448a95aa182f91e3b9b79c710ec
K8S_VERSION=v1.37.4
K8S_COMMIT=f1f5c455cad34a306c94bf844cc68f5feb1ee861
K8S_SRC_SHA256=458da57819e00d832c2bd7f96c73d87a4532c244b2a3543971115bab3dcee6ac
OFFICIAL_SHA256=a5ff029af81e589483737d40bf1e1a755bdee0cc84eebddcb270999cfbe209cf

W=/src/target/spike-kubelet
mkdir -p "$W"
cd "$W"

fetch() { # url sha256 file
  curl -fsSL --retry 3 -o "$3" "$1"
  echo "$2  $3" | sha256sum -c -
}

echo "::group::download"
fetch "https://go.dev/dl/go${GO_VERSION}.linux-amd64.tar.gz" "$GO_SHA256" go.tgz
fetch "https://dl.k8s.io/${K8S_VERSION}/kubernetes-src.tar.gz" "$K8S_SRC_SHA256" src.tgz
fetch "https://dl.k8s.io/release/${K8S_VERSION}/bin/linux/amd64/kubelet" "$OFFICIAL_SHA256" kubelet.official
rm -rf go k && mkdir k
tar xzf go.tgz
tar xzf src.tgz -C k
echo "::endgroup::"

export PATH="$W/go/bin:$PATH" GOTOOLCHAIN=local GOFLAGS=-mod=vendor GOPROXY=off
go version

ldflags() {
  local v=k8s.io/component-base/version
  local c=k8s.io/client-go/pkg/version
  local out="-s -w -buildid="
  for p in $v $c; do
    out+=" -X $p.gitVersion=${K8S_VERSION} -X $p.gitCommit=${K8S_COMMIT}"
    out+=" -X $p.gitTreeState=clean -X $p.buildDate=1970-01-01T00:00:00Z"
    out+=" -X $p.gitMajor=1 -X $p.gitMinor=37"
  done
  echo "$out"
}

build() { # output gocache
  local start end
  start=$(date +%s)
  (cd k && CGO_ENABLED=0 GOOS=linux GOARCH=amd64 GOCACHE="$2" \
    go build -trimpath -buildvcs=false -tags=selinux,notest,grpcnotrace \
      -ldflags "$(ldflags)" -o "$1" ./cmd/kubelet)
  end=$(date +%s)
  echo "built $1 in $((end - start)) s"
}

echo "::group::build (twice, separate caches)"
build "$W/kubelet" "$W/cache-1"
build "$W/kubelet.again" "$W/cache-2"
echo "::endgroup::"

echo "## kubelet ${K8S_VERSION}, CGO_ENABLED=0 (WBS 3.3)"
echo
echo "| file | bytes | sha256 |"
echo "|---|---|---|"
for f in kubelet kubelet.again kubelet.official; do
  echo "| $f | $(stat -c %s $f) | $(sha256sum $f | cut -c1-16)… |"
done
echo
if cmp -s kubelet kubelet.again; then echo "reproducible: same bytes from two builds"; else echo "NOT reproducible"; fi
echo
echo "### program headers (INTERP / DYNAMIC)"
for f in kubelet kubelet.official; do
  echo "$f: $(readelf -lW $f | grep -cE 'INTERP|DYNAMIC') of INTERP/DYNAMIC; $(readelf -lW $f | grep -o 'interpreter: [^]]*' || echo 'no interpreter')"
done
echo
echo "### erofs lz4hc (as in xtask rootfs)"
for f in kubelet kubelet.official; do
  rm -rf "stage-$f" && mkdir "stage-$f" && cp "$f" "stage-$f/kubelet"
  SOURCE_DATE_EPOCH=0 mkfs.erofs -zlz4hc -b4096 -T0 --ignore-mtime --all-root -x-1 --quiet "$f.erofs" "stage-$f"
  echo "$f: erofs $(stat -c %s $f.erofs) bytes"
done
echo
echo "### build settings (go version -m)"
for f in kubelet kubelet.official; do
  echo "$f:"
  go version -m $f | grep -E '^\s+build\s' | sed 's/^/    /' || true
done
echo
echo "### sections bigger than 1 MB"
for f in kubelet kubelet.official; do
  echo "$f:"
  readelf -SW $f | sed -n 's/^ *\[ *[0-9]*\] //p' | while read -r name _ _ _ size _; do
    bytes=$((16#$size))
    if ((bytes > 1048576)); then printf '    %-20s %d\n' "$name" "$bytes"; fi
  done
done
