# 자체 호스팅 러너 보안 설정

빌드·CI 서버 `nokos-ci`를 GitHub Actions 자체 호스팅 러너로 쓸 때의 보안 설정입니다. 처음 등록할 때와 설정을 바꿀 때 이 문서를 기준으로 확인합니다.

## 1. 왜 따로 관리해야 하나

- GitHub 기본 러너는 작업마다 새 VM에서 돌고 끝나면 지워집니다. 자체 호스팅 러너는 **같은 서버에서 계속** 돕니다. 한 작업이 남긴 파일·프로세스가 다음 작업에 영향을 줄 수 있습니다.
- 러너는 워크플로에 적힌 코드를 그대로 실행합니다. **누군가 러너에서 임의의 코드를 실행할 수 있으면, 그 사람은 서버를 장악한 것과 같습니다.**
- `runner` 사용자는 `docker` 그룹에 속합니다. docker 그룹은 사실상 root 권한과 같습니다(컨테이너로 호스트 파일시스템을 마운트할 수 있음). 그래서 이 서버는 **CI 전용**으로만 쓰고 다른 서비스를 올리지 않습니다.

따라서 핵심 원칙은 하나입니다. **신뢰할 수 없는 코드(외부 PR 등)가 이 러너에 도달할 경로를 없앤다.**

## 2. 워크플로 수준 방어 (저장소에 이미 적용됨)

| 설정 | 위치 | 효과 |
|---|---|---|
| PR 트리거 없음 | `.github/workflows/kvm.yml` | `workflow_dispatch`(수동)와 `main` 푸시만. PR 코드는 머지되기 전까지 러너에서 돌지 않음 |
| 수동 실행만 | `.github/workflows/boot-loop.yml` | `workflow_dispatch`만. 부팅 반복 시험(WBS 1.13)을 필요할 때만 돌림. `kvm.yml`과 같은 `concurrency` 그룹(`kvm-host`)이라 동시에 돌지 않음 |
| 수동 실행과 호출만 | `.github/workflows/fuzz.yml` | `workflow_dispatch`와 `kvm.yml`의 `workflow_call`만(퍼징, WBS 2.7). 직접 실행하면 `kvm-host` 그룹. `kvm.yml`에서 부르면 부른 쪽이 이미 그 그룹을 잡고 있으므로 실행별 그룹을 씀(같은 그룹을 다시 잡으면 교착) |
| `pull_request_target` 금지 | `AGENTS.md` 규칙 | PR 코드를 base 저장소 권한으로 실행하는 트리거라 특히 위험 |
| 저장소 확인 | 각 job의 `if: github.repository == 'NokOS-dev/NokOS'` | 포크에 복사된 워크플로가 실행되지 않음 |
| 최소 권한 토큰 | `permissions: contents: read` | 작업 중 GITHUB_TOKEN으로 저장소를 바꿀 수 없음. |
| 자격 증명 미보관 | `actions/checkout`의 `persist-credentials: false` | 토큰이 작업 디렉터리의 `.git/config`에 남지 않음 |
| 시크릿 없음 | — | KVM 워크플로는 시크릿을 쓰지 않음. 앞으로도 이 러너 작업에는 시크릿을 넘기지 않음 |
| 한 번에 하나 | `concurrency: kvm-host` | 메모리 10GB 서버에서 VM 작업이 겹치지 않음 |

PR 검사(`ci.yml`)는 계속 GitHub 기본 러너(`ubuntu-24.04`)에서 돕니다. 외부 PR 코드는 그쪽에서만 실행됩니다.

### 남는 위험: 브랜치 푸시로 워크플로 바꾸기

`push` 이벤트는 **푸시된 커밋에 들어 있는 워크플로 파일**을 씁니다. 저장소 쓰기 권한이 있는 사람은 `kvm.yml`의 `branches: [main]`을 지운 브랜치를 푸시해 러너에서 코드를 실행할 수 있습니다. 아래 저장소 설정으로 막습니다.

## 3. GitHub 저장소·조직 설정 (직접 해야 함)

### 3.1 외부 PR이 승인 없이 실행되지 않게 하기

**Settings → Actions → General**

1. **Fork pull request workflows in private repositories** (현재 비공개 저장소)
   - `Run workflows from fork pull requests`를 **끈 상태로 둡니다**(기본값).
   - 켜야 한다면 `Require approval for fork pull request workflows`도 함께 켭니다.
2. **Approval for running fork pull request workflows from contributors** (나중에 공개 저장소로 바꿀 때, ADR-013)
   - **`Require approval for all external contributors`**(가장 엄격한 옵션)를 고릅니다. 그러면 외부 기여자의 PR은 관리자가 승인해야 워크플로가 돕니다.
   - 승인 전에는 PR의 변경 내용, 특히 `.github/`, `xtask/`, `build.rs`, `scripts/` 변경을 먼저 읽습니다. 승인하면 해당 PR 코드가 실행됩니다.
3. **Workflow permissions**: `Read repository contents and packages permissions`를 고릅니다. `Allow GitHub Actions to create and approve pull requests`는 끕니다.
4. **Actions permissions**: `Allow NokOS-dev, and select non-NokOS-dev, actions and reusable workflows`를 고르고, GitHub가 만든 액션과 다음만 허용합니다: `Swatinem/rust-cache@*`, `taiki-e/install-action@*`, `EmbarkStudios/cargo-deny-action@*`.

> 승인 설정은 기본 러너에서 도는 `ci.yml`에 대한 방어입니다. `kvm.yml`에는 PR 트리거 자체가 없어서 승인을 하더라도 PR이 자체 호스팅 러너에서 실행되지 않습니다. 두 겹으로 막는 셈입니다.

### 3.2 워크플로 파일 변경 통제

**Settings → Rules → Rulesets** (`main` 대상 브랜치 규칙)

- PR 필수, 승인 1명 이상, `ci.yml`의 검사 통과 필수
- force push와 브랜치 삭제 금지
- `Require review from Code Owners`를 켜고 `.github/CODEOWNERS`에 다음을 둡니다(권장).
  ```text
  /.github/   @<관리자 계정>
  /scripts/   @<관리자 계정>
  ```

### 3.3 러너가 쓰일 수 있는 범위 제한

- 러너는 **저장소 수준**(Settings → Actions → Runners)으로 등록합니다. 그러면 이 저장소에서만 쓸 수 있습니다.
- 조직 수준으로 등록한다면 **러너 그룹**을 만들고 `Selected repositories`에 `NokOS`만 넣습니다. `Allow public repositories`는 끕니다.
- 조직 플랜이 지원하면 러너 그룹의 `Selected workflows`에 다음만 넣습니다.
  ```text
  NokOS-dev/NokOS/.github/workflows/kvm.yml@refs/heads/main
  ```
  이렇게 하면 2장의 "브랜치 푸시로 워크플로 바꾸기" 위험까지 막힙니다. 플랜이 지원하지 않으면 저장소 쓰기 권한을 신뢰하는 사람에게만 줍니다.

## 4. 서버 설정

| 항목 | 설정 |
|---|---|
| 실행 사용자 | `runner` 전용 사용자. 비밀번호 로그인 잠금, **sudo 권한 없음** (`scripts/provision-ci-host.sh`가 확인) |
| 그룹 | `kvm`(VM), `docker`(빌더 이미지). docker는 root급 권한이므로 서버 전체를 CI 전용으로 취급 |
| 서비스 | `svc.sh install runner`로 systemd 서비스로 실행 (root로 실행하지 않음) |
| 네트워크 | Tailscale ACL로 `nokos-ci`의 SSH(22)는 관리자 기기에서만 접근. 러너는 바깥으로 나가는 HTTPS(github.com 등, 시험 이미지를 처음 받을 때 Docker Hub — 4.1)만 필요하고 들어오는 포트는 필요 없음 |
| 테스트 VM 포트 | 클러스터 SSH(2220~)와 API(16443) 포워딩은 `127.0.0.1`에만 열림 |
| 시크릿 | 서버에 클라우드 자격 증명, 서명 키 등을 두지 않음. 릴리스 서명 키는 HSM/KMS(계획서 6장) |
| 복구 | 러너 등록 직후 Proxmox 스냅샷을 만들어 둠. 침해가 의심되면 러너를 GitHub에서 제거하고 스냅샷이나 새 VM으로 다시 만듦 |
| 정리 | 워크플로가 끝날 때 `cluster down`, `docker image prune` 실행. 디스크는 주기적으로 `docker system df`로 확인 |
| 업데이트 | Ubuntu 보안 업데이트(unattended-upgrades) 유지. 러너 프로그램은 자동 업데이트 허용 |

에이전트는 이 서버에 SSH로 접속하지 않습니다. 서버 변경은 `scripts/`의 스크립트로 만들고 사람이 실행합니다(`AGENTS.md`).

### 4.1 시험 이미지 (WBS 2.14, #87)

VM 사례 `apps`는 nginx·redis·postgres 공식 이미지를 씁니다. #52 결정대로 러너가 **처음 한 번만** Docker Hub에서 받고, 이후에는 캐시만 씁니다.

| 항목 | 내용 |
|---|---|
| 받는 곳 | Docker Hub `registry-1.docker.io` (익명, HTTPS). 토큰은 `auth.docker.io`에서 받음. 자격 증명·시크릿 없음 |
| 받는 것 | `xtask/src/test_images.rs`에 **인덱스 다이제스트로 고정**한 이미지의 linux/amd64 부분만. 태그는 따라가지 않음 |
| 받는 도구 | 노드와 같은 nok-image 레지스트리 클라이언트. 모든 매니페스트·blob을 받으면서 다이제스트를 검사하고, 맞은 것만 저장 |
| 캐시 위치 | `$NOK_CACHE_DIR/test-images` (서버: `/home/runner/.cache/nokos/test-images`). nok-image 저장소 배치(`blobs/sha256/<다이제스트>`, `refs/`) |
| 크기 | 압축 상태로 약 200MB |
| 캐시가 오염되면 | `cargo xtask test vm`이 쓸 때마다 모든 blob을 다시 해시합니다. 다르거나 없으면 그 blob을 지우고 한 번 다시 받습니다. 그래도 다르면 시험이 실패합니다. VM 안 nokd도 받은 blob의 다이제스트를 다시 검사하므로, 고정된 다이제스트와 다른 내용은 시험 VM에서 실행되지 않습니다 |
| 시험 VM | 인터넷에 나가지 않습니다. 이미지를 `test.local/...` 이름으로 받고, 미러는 `127.0.0.1`의 xtask 읽기 전용 레지스트리(QEMU 게이트웨이 `10.0.2.2`)뿐입니다. `test.local`은 밖에 없는 이름이라 미러가 실패해도 Docker Hub로 넘어가지 않습니다 |
| 다이제스트 바꾸기 | `test_images.rs`의 값을 PR로 바꿉니다. 새 다이제스트는 다음 실행에서 한 번 받습니다. 옛 blob은 남으므로 디스크가 부족하면 사람이 `test-images` 디렉터리를 지웁니다(다음 실행에서 다시 받음) |

### 4.2 CNI 플러그인 (WBS 3.6, #99)

rootfs의 `/usr/libexec/cni`에 들어가는 bridge·host-local·portmap(#94 결정 4)은 `cargo xtask cni`가 러너(빌더 밖)에서 받습니다. 이 바이너리는 OS 이미지에 들어가므로 해시로 고정합니다.

| 항목 | 내용 |
|---|---|
| 받는 곳 | GitHub 릴리스 `github.com/containernetworking/plugins/releases/download/v1.10.0/` (익명, HTTPS, `curl --proto =https`). 자격 증명·시크릿 없음 |
| 받는 것 | `cni-plugins-linux-amd64-v1.10.0.tgz`(약 79MB). `xtask/src/cni.rs`에 **sha256으로 고정**(arm64도 같이 고정). 태그를 따라가지 않음 |
| 검사 | 받은 파일의 sha256이 다르면 지우고 실패. 푼 뒤 세 플러그인이 정적 링크(ELF에 `PT_INTERP` 없음)인지 확인하고, 아니면 실패 |
| 캐시 위치 | `$NOK_CACHE_DIR/cni-plugins-linux-amd64-v1.10.0.tgz` (서버: `/home/runner/.cache/nokos/`). 쓸 때마다 sha256을 다시 검사하고, 다르면 한 번 다시 받음 |
| 결과 | `target/cni/x86_64/`에 세 플러그인과 `LICENSE`(Apache-2.0)만. 빌더 안의 `cargo xtask rootfs`가 여기서 읽음 |
| 시험 VM | `cni` 사례가 같은 플러그인을 initramfs에 넣어 실행. VM은 인터넷에 나가지 않음 |
| 버전 바꾸기 | `cni.rs`의 URL·sha256을 PR로 바꿈. 릴리스 페이지의 다이제스트와 대조 |

### 4.3 kubelet 소스와 Go 툴체인 (WBS 3.9, ADR-019)

rootfs의 `/usr/bin/kubelet`은 `cargo xtask kubelet`이 러너(빌더 밖)에서 소스로 빌드합니다. 빌드 결과가 OS 이미지에 들어가므로 입력과 결과를 모두 해시로 고정합니다.

| 항목 | 내용 |
|---|---|
| 받는 곳 | `dl.k8s.io/v1.37.4/kubernetes-src.tar.gz`, `go.dev/dl/go1.26.11.linux-amd64.tar.gz` (익명, HTTPS, `curl --proto =https`). `--compare`일 때만 공식 바이너리 `dl.k8s.io/release/v1.37.4/bin/linux/amd64/kubelet`. 자격 증명·시크릿 없음 |
| 고정 | 세 파일의 sha256과 **빌드 결과의 sha256**을 `xtask/src/kubelet.rs`에 고정. 결과가 다르면 실패(재현성 검사) |
| 빌드 | Go를 `GOFLAGS=-mod=vendor GOPROXY=off GOSUMDB=off GOTOOLCHAIN=local GOENV=off`로 실행: 소스에 든 vendor만 쓰고 네트워크에 나가지 않음. `CGO_ENABLED=0`이라 C 컴파일러를 쓰지 않음 |
| 작업 디렉터리 | `target/kubelet-build`(소스·Go 캐시, 수 GB). 빌드가 끝나면 지움 |
| 캐시 위치 | 받은 파일은 `$NOK_CACHE_DIR/`에, 빌드 결과와 고지문은 `$NOK_CACHE_DIR/kubelet-v1.37.4-linux-amd64/`에. 결과의 sha256이 맞으면 빌드를 건너뜀 |
| 결과 | `target/kubelet/x86_64/`에 `kubelet`, Kubernetes `LICENSE`, Go `LICENSE`. 빌더 안의 `cargo xtask rootfs`가 여기서 읽음 |
| 노트북 | Linux x86_64가 아니면 실행을 거절함(x86_64 빌드는 서버에서만) |
| 버전 바꾸기 | `kubelet.rs`의 버전·커밋과 해시 네 개(소스, Go, 공식 바이너리, 빌드 결과)를 PR로 바꿈. CRI proto도 같은 태그로(ADR-019) |

### 4.4 시험 클러스터 (WBS 0.7, 3.10, #111)

`cluster=true`일 때 `kernel` 작업 끝에서 Ubuntu 컨트롤 플레인과 NokOS 워커를 띄웁니다. 러너는 Ubuntu 클라우드 이미지만 받고, 나머지는 VM 안에서 받습니다.

| 항목 | 내용 |
|---|---|
| 러너가 받는 것 | Ubuntu 클라우드 이미지 `cloud-images.ubuntu.com/resolute/20261108/`(sha256 고정, `$NOK_CACHE_DIR`에 캐시) |
| 컨트롤 플레인 VM이 받는 것 | Ubuntu 패키지, `pkgs.k8s.io`의 kubeadm·kubelet·kubectl `1.37.4-1.1`(서명 키로 검증), 컨트롤 플레인·kube-proxy·CoreDNS 이미지(`registry.k8s.io`) |
| NokOS 워커가 받는 것 | flannel(`ghcr.io/flannel-io/flannel:v0.28.11`, `flannel-cni-plugin:v1.10.0-flannel1`), kube-proxy, 시험 워크로드(agnhost) 이미지. 레지스트리 이름과 태그는 매니페스트 그대로. nokd가 받은 blob의 다이제스트를 검사 |
| flannel 매니페스트 | 받지 않음. 릴리스 파일(sha256 `bc9e5462…8133`)을 `tests/cluster/flannel.yaml`로 저장소에 넣고 바꾼 곳을 머리에 적음 |
| 네트워크 | NokOS 워커는 클러스터망(10.77.0.0/24)에만 있고, 컨트롤 플레인이 masquerade로 QEMU NAT에 넘겨 줌. VM은 HTTPS 말고 DNS(QEMU `10.0.2.3`)와 SNTP(UDP 123, 노드 기본값 `time.cloudflare.com`)도 씀. 들어오는 포트는 컨트롤 플레인 SSH·API 포워딩(`127.0.0.1`)뿐 |
| 비밀값 | 부트스트랩 토큰과 클러스터 CA 키는 실행마다 새로 만들고 `target/cluster/`에만 둠. artifact에는 시리얼 콘솔만 올림(nokd는 토큰을 로그에 남기지 않음, ADR-021). 끝나면 `cluster down`이 지움 |

### 4.5 CRI 전체 호환성 시험 (WBS 3.14, #132)

`critest=true` 수동 실행에서 클러스터와 순차적으로 NokOS 시험 VM 한 대(2 vCPU, 3 GiB)를 띄웁니다. `cargo xtask test critest`는 다음 입력을 러너에서 검증한 뒤 시험에 씁니다.

| 항목 | 출처와 검사 |
|---|---|
| 공식 critest 목록 | cri-tools v1.37.0 linux/amd64 릴리스 tarball의 SHA-256을 `xtask/src/test_critest.rs`에 고정합니다. 공식 바이너리는 dry-run 비교에 씁니다. |
| 게스트 critest 및 Ginkgo CLI | 해시를 고정한 v1.37.0 소스와 vendor의 Ginkgo v2.32.1을 ADR-019의 Go 1.26.11로 정적 빌드합니다. GOPROXY·GOSUMDB·GOTOOLCHAIN 자동 다운로드를 끕니다. Stub의 등록 이름만 인덱스별 고정값으로 지정하고 142개 등록 및 137개 기본 선택을 공식 목록과 대조합니다. |
| 시험 AppArmor 도구 | 기존 `xtask/src/test_apparmor.rs`에서 고정한 Debian bookworm AppArmor 3.0.8-3 parser 및 include·ABI·loader를 시험 initramfs에 넣습니다. 게스트의 root 전용 시험 진입점은 고정된 정책과 parser 인자만 허용합니다. |
| 시험 워크로드 이미지 | `registry.k8s.io`, `gcr.io/k8s-staging-cri-tools`의 원래 이미지 이름과 태그에 대응하는 인덱스 또는 매니페스트 SHA-256을 `xtask/src/test_critest/images.rs`에 고정합니다. `k8s.gcr.io/pause:3.9`는 같은 pause 이미지의 미러로 제공합니다. 캐시 위치 및 매 blob 검증은 4.1과 같습니다. |
| 시험 호스트 도구 | `registry.k8s.io/kube-proxy:v1.37.4`의 amd64 Debian bookworm 기반 레이어에서 `nft`, `sleep` 및 필요한 라이브러리만 추출합니다. `ipcmk`는 Debian util-linux 2.38.1-5+deb12u3 패키지에서 추출합니다. 두 파일의 SHA-256은 `xtask/src/test_critest/host_tools.rs`에 고정합니다. 러너에 설치하거나 운영 rootfs에 넣지 않습니다. |
| 다운로드 | 모든 아카이브는 `$NOK_CACHE_DIR`에 캐시하며 HTTPS로만 받고 해시가 일치할 때만 사용합니다. 자격 증명이나 시크릿을 사용하지 않습니다. |

- VM의 IPv4는 게이트웨이 없이 고정하며 DNS는 루프백으로, QEMU의 IPv6 외부 연결은 끕니다. 시험용 이미지와 시간 서버는 QEMU 게이트웨이 `10.0.2.2`의 러너 루프백 포트로 접근합니다. 이미지의 원본 이름은 미러 설정으로 보존합니다. 호스트 포워딩을 열지 않습니다.
- 4 GiB STATE 디스크, 읽기 전용 설정 드라이브(NOKCONFIG), 별도 FAT 시험 드라이브(NOKTEST)를 실행마다 새로 만듭니다. `nok.test=critest` 시험 예제가 FAT에서 바이너리를 읽고 실제 nokd 소켓에 연결합니다. 시험 결과 JSON을 드라이브에 기록하고 내린 뒤 러너가 가져갑니다. 시험 initramfs의 도구 및 라이브러리는 운영 이미지와 배포물에 포함되지 않습니다.
- NRI에는 게스트 NOKCONFIG에서 허용한 두 Stub만 등록할 수 있습니다. 두 항목은 개별 시험 중에 연결되며 연결이 없을 때도 다른 검증은 일반 CRI 호출을 수행합니다. NRI 소켓은 게스트의 root 전용 경로에 둡니다.
- 결과 artifact에는 콘솔, 공식 및 게스트 시험 목록, 결과 JSON, 집계 및 환경 오류만 넣습니다. 원시 디스크, 시험 바이너리, 설정 파일은 올리지 않습니다.

## 5. 나중에 검토할 것

- **일회용(ephemeral) 러너**: `config.sh --ephemeral`로 작업 하나마다 러너를 새로 등록합니다. 작업 사이에 남는 상태를 없앨 수 있지만, 재등록 자동화(토큰 발급)가 필요합니다. 외부 기여자를 받기 시작하면 도입을 검토합니다.
- **VM 격리 러너**: 작업마다 새 VM에서 러너를 돌리는 방식입니다. 서버 메모리를 늘린 뒤 검토합니다.

## 6. 점검 체크리스트

- [ ] Settings → Actions → General: 포크 PR 워크플로 실행 꺼짐(비공개) / 모든 외부 기여자 승인 필요(공개)
- [ ] Workflow permissions: 읽기 전용, PR 생성·승인 꺼짐
- [ ] 허용 액션 목록 제한
- [ ] `main` 규칙: PR 필수, 검사 필수, force push 금지, Code Owners 리뷰
- [ ] 러너가 저장소 수준으로 등록됨 (또는 그룹이 이 저장소와 `kvm.yml@main`으로 제한됨)
- [ ] `runner` 사용자에 sudo 없음, 서비스가 `runner`로 실행됨
- [ ] Tailscale ACL로 SSH 접근 제한
- [ ] 등록 직후 Proxmox 스냅샷
