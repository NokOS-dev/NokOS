# 개발 가이드

새 개발자가 이 문서만 보고 빌드와 테스트를 돌릴 수 있게 하는 것이 목표입니다 (Phase 0 완료 기준). 코드를 고치는 사람을 위한 문서입니다. 디스크 이미지를 만들어 켜고 nokctl로 다루는 순서는 [빌드·실행 가이드](guide.md)를 보세요.

## 1. 준비물

| 도구 | 용도 | 비고 |
|---|---|---|
| [rustup](https://rustup.rs) | Rust 툴체인 | 버전·타깃은 `rust-toolchain.toml`이 자동으로 맞춤 |
| Docker | 빌더 컨테이너 | 리눅스 전용 도구(erofs, veritysetup, QEMU 등)는 빌더 안에서 실행 |
| QEMU | VM 실행 | 빌더 이미지에 포함. 리눅스 호스트에서는 KVM 권장 |

macOS(Apple Silicon 포함)에서도 Rust 빌드·테스트와 musl 정적 빌드가 됩니다. musl 타깃은 `rust-lld`로 링크하므로 별도 크로스 링커가 필요 없습니다(`.cargo/config.toml`).

TLS 암호화 크레이트 `ring`에 C 코드가 있어 musl 빌드에는 C 컴파일러가 필요합니다. `cargo xtask build`가 알아서 고릅니다.

- 리눅스: `musl-gcc`(같은 CPU용) 또는 `clang`
- macOS: `clang`(Xcode 명령줄 도구)과 `llvm-ar`(`rustup component add llvm-tools`)

`cargo clippy --target x86_64-unknown-linux-musl`을 macOS에서 직접 실행할 때는 `xtask/src/cc.rs`의 `CC_`와 `CFLAGS_` 환경 변수를 지정합니다. nokd 시험은 인증서를 만들 때 `openssl` 명령을 씁니다.

## 2. 빌드와 테스트

```sh
git clone https://github.com/NokOS-dev/NokOS.git && cd NokOS
rustup toolchain install          # rust-toolchain.toml 기준으로 설치

cargo build --workspace           # 호스트용 빌드
cargo test --workspace            # 또는 cargo nextest run --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings

cargo xtask build                 # OS 바이너리(nok-init, nokd, nokctl) musl 정적 빌드, x86_64
cargo xtask build --arch aarch64
```

PR을 올리기 전에 위 검사(fmt, clippy, test)를 통과해야 합니다. CI(`.github/workflows/ci.yml`)도 같은 검사와 `cargo deny check`를 돌립니다.

## 3. 빌더 컨테이너

툴체인과 이미지 조립 도구 버전을 고정한 컨테이너입니다(`builder/Dockerfile`). 릴리스 빌드와 리눅스 전용 작업은 여기서 실행합니다.

```sh
cargo xtask builder image                         # nokos-builder:dev 이미지 생성
cargo xtask builder run cargo nextest run --workspace
cargo xtask builder run cargo deny check all
cargo xtask builder run bash                      # 대화형 쉘
```

빌더 컨테이너는 **호스트 사용자의 UID/GID로 실행**됩니다(`--user $(id -u):$(id -g)`). 그래서 작업 폴더에 생기는 파일이 root 소유가 되지 않습니다. root 소유 파일이 남으면 다음 CI 작업의 checkout이 실패합니다. 이미지 안에는 그 UID의 계정이 없으므로 `HOME`과 `CARGO_HOME`을 작업 폴더 아래로 지정합니다.

| 경로 (컨테이너 안) | 용도 |
|---|---|
| `/src/target/builder/` | 빌드 산출물 (`CARGO_TARGET_DIR`), 호스트와 섞이지 않게 분리 |
| `/src/target/builder/home` | `HOME` |
| `/src/target/builder/cargo-home` | `CARGO_HOME` (크레이트 캐시, 실행 사이에 유지) |
| `/src/target/builder/cache` | 커널·VM 이미지 다운로드 캐시 (`NOK_CACHE_DIR`) |

툴체인은 이미지의 `RUSTUP_HOME`, 도구(cargo-nextest, cargo-deny)는 `/usr/local/cargo/bin`에 있습니다. `/dev/kvm`이 있으면 장치와 그 그룹(`--group-add`)을 함께 넘깁니다.

## 4. VM 실행

```sh
cargo xtask vm --kernel path/to/bzImage --initrd path/to/initramfs.cpio.gz
cargo xtask vm --kernel bzImage --dry-run         # QEMU 명령만 출력
cargo xtask vm --disk target/image/x86_64/nokos.img   # 디스크 이미지를 UEFI(OVMF)로 부팅
```

`--config-drive drive.img`는 설정 드라이브를 두 번째 디스크로 붙이고, `--api-port 50443`은 VM의 관리 API를 이 컴퓨터의 127.0.0.1에만 엽니다. 디스크 이미지를 켜서 nokctl로 접속하는 전체 순서는 [빌드·실행 가이드](guide.md#6-qemu로-실행-linux-kvm)에 있습니다.

`/dev/kvm`이 있으면 KVM 가속, 없으면 TCG(소프트웨어 에뮬레이션)로 실행합니다. `--kernel` 없이 `--disk`만 주면 `cargo xtask ovmf`로 복사한 펌웨어가 디스크를 부팅합니다. 디스크 이미지를 만드는 방법은 아래 "디스크 이미지 (WBS 1.9)"를 참고하세요. 디스크에 쓰므로 이미지를 지키려면 qcow2 overlay(`qemu-img create -f qcow2 -F raw -b nokos.img node.qcow2`)를 씁니다.

## 5. xtask 명령 현황

| 명령 | 상태 | KVM 필요 |
|---|---|---|
| `cargo xtask build` | 동작 | - |
| `cargo xtask vm` | 동작 (커널 직접 지정, 또는 디스크 이미지를 UEFI로 부팅. `--config-drive`, `--api-port`) | 권장 (없으면 TCG) |
| `cargo xtask test vm` | 동작: NokOS 커널로 nok-init을 PID 1로 부팅해 마운트, 로그, 서비스 재시작, 좀비 회수, 재부팅, 전원 차단, 진짜 nokd의 시작과 정상 종료, DHCP와 정적 IP, 시간 동기화, 설정 드라이브, STATE 파티션, VM 밖에서 nokctl로 접속과 재부팅 확인, 부팅 타임라인, 디스크 이미지를 UEFI로 부팅, 설정 드라이브의 관리 API 인증서, nokd 강제 종료 뒤 컨테이너 복구, 관리 API로 디버그 컨테이너 pull·run·ps·stop·rm(시험용 레지스트리), 공식 nginx·redis·postgres 실행과 메모리·CPU 제한, 그 사이 nokd 강제 종료(`apps`). 커널, e2fsprogs, 디스크 이미지, OVMF를 먼저 준비해야 함 | 권장 (없으면 TCG) |
| `cargo xtask test boot-loop` | 동작: 디스크 이미지를 UEFI로 100번 부팅하고(매번 전원 차단), 디스크를 키운 뒤 5번 더 부팅. STATE 유지 확인, 부팅 단계별 통계(WBS 1.13). e2fsprogs, 디스크 이미지, OVMF를 먼저 준비해야 함 | 필요 (서버에서만) |
| `cargo xtask test cri` | 동작 (WBS 3.1): nok-cri의 CRI 소켓을 띄우고 고정한 crictl v1.37.0으로 `version`·`info`·`runtime-config`(CGROUPFS), `pods`(빈 목록), xtask 레지스트리 이미지의 `pull`·`images`·`inspecti`·`imagefsinfo`·`rmi`(WBS 3.7)를 확인. VM 없음, Linux x86_64 전용 | - (서버 kvm.yml에서 실행) |
| `cargo xtask kernel` | 동작 (WBS 1.1): 고정 버전 커널을 `kernel/` 설정 조각으로 빌드. 리눅스 전용 | - |
| `cargo xtask rootfs` | 동작 (WBS 1.9): 읽기 전용 루트 파일시스템(erofs)을 `target/image/x86_64`에 만듦. 빌더 안에서 실행 | - |
| `cargo xtask disk` | 동작 (WBS 1.9): GPT 디스크 이미지와 GPL 소스(`sources/`), `SHA256SUMS`. `--qcow2`는 qcow2 사본, `--check`는 두 번 만들어 바이트 비교. 빌더 안에서 실행 | - |
| `cargo xtask ovmf` | 동작 (WBS 1.9): 빌더 이미지의 고정 OVMF를 `target/ovmf`로 복사(시험 전용). 빌더 안에서 실행 | - |
| `cargo xtask e2fsprogs` | 동작 (WBS 1.8): 빌더 이미지의 mke2fs, e2fsck, resize2fs를 `target/e2fsprogs`로 복사. 빌더 안에서 실행 | - |
| `cargo xtask kubelet` | 동작 (WBS 3.9): 고정한 소스와 Go로 kubelet을 CGO 없이 빌드해 `target/kubelet`에 둠(결과 sha256 검사, `NOK_CACHE_DIR`에 캐시). `--compare`는 공식 빌드 크기 비교. 서버(Linux x86_64)에서 빌더 밖에서만 | - (서버 kvm.yml에서 실행) |
| `cargo xtask proto` | 동작: 관리 API와 CRI(`crates/nok-cri/proto/README.md`)의 Rust 코드를 proto 파일에서 생성. `--check`는 비교만 함. `protoc`가 있는 빌더에서 실행 | - |
| `cargo xtask builder image / run` | 동작. `--fuzz`는 퍼징 이미지 | - |
| `cargo xtask fuzz build / run / cmin` | 동작 (WBS 2.7): 퍼징 이미지 안에서 실행 | - |
| `cargo xtask cluster up / status / smoke / logs / ssh / down` | 동작 (WBS 0.7, 3.10): Ubuntu 컨트롤 플레인 + NokOS 워커(`--worker-os ubuntu`는 비교용) | **필수** |
| `uki`, `bench` | Phase 4, 5 | |

### 노드 네트워크 (WBS 1.6)

nokd가 첫 번째 네트워크 카드를 켜고 DHCP로 주소를 받습니다. 머신 설정(아래)이 있으면 그것을 쓰고, 없으면 nokd 실행 옵션을 씁니다.

| 옵션 | 뜻 |
|---|---|
| `--net-interface eth1` | 사용할 네트워크 카드 |
| `--net-address 10.0.0.5/24` | 정적 IP. 없으면 DHCP |
| `--net-gateway 10.0.0.1` | 정적 IP의 게이트웨이 |
| `--net-dns 10.0.0.2` | 정적 IP의 DNS 서버. 세 개까지 |
| `--ntp-server time.example.com:123` | 시간 서버. 세 개까지. 기본값 `time.cloudflare.com` |

DNS 서버는 `/run/nok/resolv.conf`에 씁니다. 루트 파일 시스템(1.9)에서 `/etc/resolv.conf`를 이 파일에 연결해야 합니다. nok-init가 시작하지 않은 nokd는 네트워크와 시계를 바꾸지 않습니다.

### 시간 동기화 (WBS 1.7)

네트워크가 연결되면 nokd가 SNTP로 시계를 맞춥니다. DHCP가 시간 서버(옵션 42)를 알려 주면 그 서버를, 아니면 `--ntp-server`의 서버를 씁니다.

- 서버마다 네 번 묻고, 응답 중 가장 빨리 온 것을 씁니다. 형식이 틀리거나, 요청에 넣은 무작위 값을 돌려주지 않거나, 1초 넘게 걸린 응답은 버립니다.
- 차이가 0.128초보다 크면 시계를 한 번에 맞추고, 작으면 그대로 둡니다. 시계를 뒤로 돌리면 경고를 남깁니다. 2026년 이전 시각은 거절합니다.
- 성공하면 1024초마다, 실패하면 8초부터 두 배씩 1024초까지 늘려 다시 시도합니다.
- 하드웨어 시계(RTC)에는 쓰지 않습니다. 시간을 맞추지 못해도 관리 API는 열려 있습니다.

### 머신 설정 (WBS 1.5)

nokd는 시작할 때 설정 드라이브를 찾습니다. 설정 드라이브는 라벨이 `NOKCONFIG`인 FAT 디스크이고, 그 안의 `config.yaml`을 읽습니다. 라벨은 커널 커맨드라인의 `nok.config.label=`로 바꿀 수 있습니다.

```yaml
version: 1
hostname: node-1                 # 선택
network:                         # 선택
  interface: eth0                # 선택
  ipv4: dhcp                     # 또는 아래처럼 정적 IP
  # ipv4: { address: 10.0.0.5/24, gateway: 10.0.0.1, dns: [10.0.0.2] }
time:                            # 선택
  servers: [time.example.com]    # 세 개까지
registries:                      # 선택 (WBS 2.13)
  mirrors: {docker.io: ["https://mirror.example.com"]}
  insecure: ["10.0.0.9:5000"]
  auth: {ghcr.io: {username: bot, password: "..."}}
cluster:                         # 선택 (WBS 3.9, ADR-021). 있으면 hostname 필수
  server: https://10.0.0.1:6443
  ca: |                          # 클러스터 CA 인증서(PEM)
    -----BEGIN CERTIFICATE-----
    ...
    -----END CERTIFICATE-----
  bootstrap_token: abcdef.0123456789abcdef
  dns: [10.96.0.10]              # 선택: clusterDNS
  domain: cluster.local          # 선택
  labels: {nokos.dev/pool: a}    # 선택
  taints: [{key: dedicated, value: gpu, effect: NoSchedule}]   # 선택
```

```sh
mkfs.fat -C -n NOKCONFIG drive.img 1024
mcopy -i drive.img config.yaml ::config.yaml
cargo xtask vm --kernel bzImage --initrd initramfs.cpio --disk drive.img
```

- 알 수 없는 필드, 다른 버전, 64KiB보다 큰 파일, 너무 깊은 구조는 거절합니다.
- 설정에 있는 항목은 nokd 실행 옵션보다 앞섭니다. 둘 다 있으면 실행 옵션을 무시하고 경고를 남깁니다. 설정에 없는 항목은 실행 옵션이나 기본값을 씁니다.
- 잘못된 설정은 하나도 쓰지 않습니다. 이유(줄, 칸, 필드)를 로그에 남기고, 마지막 성공 설정(`/var/lib/nok/config.yaml`, 권한 0600)이나 기본값을 씁니다. 관리 API는 계속 열려 있습니다. 드라이브가 없으면 기본값을 씁니다.
- 오류 메시지에는 설정 파일의 내용을 넣지 않습니다. 비밀 값이 들어갈 수 있기 때문입니다.
- 마지막 성공 설정은 STATE 파티션이 있을 때만 재부팅해도 남습니다.
- 설정을 바꾸려면 nokd를 다시 시작해야 합니다.

### 관리 API 인증서 (#48)

디스크 이미지로 켠 노드는 설정 드라이브의 `pki/` 폴더(`ca.crt`, `node.crt`, `node.key`)에서 관리 API 인증서를 받아 `/var/lib/nok/pki`에 둡니다. 인증서를 만드는 OpenSSL 명령과 드라이브 만들기는 [빌드·실행 가이드](guide.md#5-인증서-만들기)에 있습니다. 아래는 노드의 규칙입니다.

- **적용:** nokd는 부팅 때 관리 API를 열기 전에 드라이브를 한 번 읽습니다. 세 파일이 모두 있고, TLS 설정을 만들어 보아 쓸 수 있을 때만 노드에 복사합니다(파일마다 원자적 쓰기). 내용이 같으면 쓰지 않습니다.
- **잘못된 경우:** 일부만 있거나, 64KiB보다 크거나, 키와 인증서의 짝이 맞지 않으면 아무것도 바꾸지 않습니다. 오류를 로그에 남기고 있던 인증서를 씁니다. `config.yaml`은 이와 상관없이 따로 적용합니다.
- **드라이브가 없거나 `pki/`가 없을 때:** 노드에 있던 인증서를 그대로 씁니다. 첫 부팅 뒤 드라이브를 떼어도 됩니다. 노드의 인증서를 지우는 방법은 없습니다.
- **교체:** 드라이브의 파일을 바꾸고 재부팅합니다.
- **`/var`가 메모리에 있을 때:** 이번 부팅에는 쓰지만 다음 부팅에는 남지 않는다고 경고합니다.
- **nokd 옵션:** 드라이브의 인증서를 쓰면 `--ca`, `--cert`, `--key`를 무시하고 경고합니다.
- **비밀:** 키 내용은 로그와 오류 메시지에 나오지 않습니다. 드라이브는 읽기 전용으로 잠깐 마운트했다가 내리고, 드라이브의 파일은 건드리지 않습니다. 드라이브 이미지를 볼 수 있는 사람(예: 하이퍼바이저 관리자)은 키도 볼 수 있습니다.

`cargo xtask test vm`은 VM의 관리 API를 이 컴퓨터의 127.0.0.1에만 엽니다. 설정 드라이브 시험에는 `mkfs.fat`, `mcopy`, `mmd`(dosfstools, mtools)가 필요합니다. 시험용 시간 서버도 127.0.0.1에 띄웁니다. 이 서버는 3시간 뒤의 시각을 알려 주고, 요청마다 가짜 응답도 하나 보냅니다. `openssl`과 `curl` 명령이 필요합니다.

### STATE 파티션 (WBS 1.8)

nok-init은 서비스보다 먼저 `nok-state`를 한 번 실행해 `/var`를 준비합니다([ADR-014](adr/014-상태-파티션-준비.md)).

- **찾기:** 파티션 유형 GUID가 `4d21b016-b534-45c2-a9fb-5c16e091fd2d`(Discoverable Partitions Specification의 var)이고 이름이 `nok-state`인 GPT 파티션을 찾습니다. 모든 디스크를 통틀어 하나일 때만 씁니다. 설정 드라이브는 뺍니다.
- **늘리기:** 디스크가 커졌으면 마지막 파티션인 STATE를 디스크 끝(1MiB 단위)까지 늘리고 재부팅합니다. 커널은 부팅할 때 새 크기를 읽습니다. 다음 부팅에서 파일시스템을 마운트한 채 늘립니다.
- **포맷:** 앞 1MiB와 끝 1MiB가 모두 0인 파티션만 포맷합니다. 라벨 `nok-state-new`로 포맷한 뒤 `nok-state`로 바꿉니다. 그 밖의 데이터가 있으면 손대지 않습니다.
- **마운트:** 라벨이 `nok-state`인 ext4는 `e2fsck -p`로 검사한 뒤 `/var`에 `rw,nodev,nosuid,noatime,errors=remount-ro`로 마운트합니다.
- **실패:** STATE 파티션이 없거나 쓸 수 없거나 5분 안에 끝나지 않으면 `/var`는 tmpfs가 됩니다. 이유는 로그와 `/run/nok/var-in-memory`에 남습니다. 부팅은 계속됩니다.
- `/var/lib/nok`(0700)와 `/var/log`(0755)는 어느 경우든 만듭니다.

mke2fs, e2fsck, resize2fs는 e2fsprogs(GPL-2)를 빌더 이미지에서 고정한 소스로 정적 빌드합니다. 소스와 고지는 이미지의 `/opt/e2fsprogs/src`에 있습니다. `cargo xtask test vm`은 이 프로그램을 initramfs에 넣으므로 먼저 복사해 둡니다.

```sh
cargo xtask builder image
cargo xtask builder run cargo xtask e2fsprogs     # target/e2fsprogs/x86_64
```

시험의 STATE 디스크(64MiB, 나중에 128MiB로 키움)는 xtask가 nok-state의 GPT 코드로 만듭니다. 외부 도구는 필요 없습니다.

### 디스크 이미지 (WBS 1.9)

배치와 부팅 방법은 [ADR-015](adr/015-디스크-배치와-Phase-1-부팅.md)를 따릅니다.

```sh
cargo xtask builder run cargo xtask kernel
cargo xtask builder run cargo xtask e2fsprogs
cargo xtask builder run cargo xtask rootfs        # target/image/x86_64/rootfs.erofs
cargo xtask builder run cargo xtask disk --check  # target/image/x86_64/nokos.img
cargo xtask builder run cargo xtask ovmf          # target/ovmf (시험용 펌웨어)
```

| 순서 | 파티션 (GPT 이름) | 크기 | 내용 |
|---|---|---|---|
| 1 | ESP (`esp`) | 256MiB | FAT32. 커널을 `\EFI\BOOT\BOOTX64.EFI`에 둠 |
| 2 | ROOT-A (`nok-root-a`) | 1GiB | erofs 루트 |
| 3 | ROOT-B (`nok-root-b`) | 1GiB | 비움 (Phase 4) |
| 4, 5 | VERITY-A·B (`nok-verity-a`, `-b`) | 64MiB씩 | 비움 (Phase 4) |
| 6 | STATE (`nok-state`) | 64MiB | 비움. 첫 부팅 때 포맷하고 디스크 끝까지 늘림(ADR-014) |

- **부팅:** UEFI 펌웨어가 ESP의 커널(EFI stub)을 바로 실행합니다. 부트로더와 initramfs는 없습니다. 커널 인자는 커널 설정에 들어 있습니다(`console=ttyS0 root=PARTLABEL=nok-root-a rootfstype=erofs ro rootwait init=/usr/bin/nok-init`).
- **루트:** `/usr/bin`에 nok-init, nok-state, nokd, `/usr/sbin`에 e2fsprogs 세 프로그램, `/etc/os-release`, `/etc/resolv.conf`(`/run/nok/resolv.conf`로 가는 링크), `/usr/share/licenses`의 라이선스 고지가 있습니다. 모두 root 소유이고 읽기 전용입니다. 파일 목록과 sha256은 `rootfs.manifest`에 있습니다.
- **같은 입력, 같은 이미지:** 시각, UUID, GUID, FAT 볼륨 ID를 고정합니다. `--check`가 두 번 만들어 비교합니다.
- **GPL 소스:** 이미지에 들어가는 커널과 e2fsprogs의 소스, 커널 설정 조각을 `sources/`에 함께 둡니다. 이미지를 밖에 줄 때는 `sources/`도 함께 줍니다.
- **시험:** `cargo xtask test vm`의 `disk-*` 다섯 부팅이 이 이미지를 OVMF로 부팅합니다. qcow2 overlay를 쓰므로 이미지는 바뀌지 않습니다.
  - 첫 부팅은 STATE를 포맷한 뒤 전원을 끊듯이 끝나고, 두 번째는 포맷하지 않고 검사만 하며, 세 번째는 디스크를 64MiB 키워 STATE가 늘어나는지 봅니다.
  - `disk-pki`는 `pki/`가 든 설정 드라이브를 붙여, 밖에서 nokctl로 버전, 로그, 부팅 타임라인, 권한을 확인하고 재부팅시킵니다. `disk-pki-kept`는 `pki/`가 없는 드라이브로 STATE에 남은 인증서가 쓰이는지 봅니다.

### nokctl (WBS 1.11)

명령, 옵션, 인증서 파일의 기본 경로, 종료 코드는 [빌드·실행 가이드](guide.md#8-nokctl)에 있습니다. 아래는 구현 규칙입니다.

- 항상 mTLS로 접속하며, 인증서 검증을 끄는 방법은 없습니다. 노드 인증서의 SAN에 `--node`의 이름이나 주소가 있어야 합니다.
- 메시지 크기, 접속·응답 제한 시간은 `crates/nokctl/src/client.rs`에 있습니다.

재부팅이나 전원 차단 중에 연결이 끊기거나 시간이 초과되면, 노드가 요청을 실행했는지 알 수 없습니다. 오류에 그렇게 표시합니다.

### 부팅 타임라인 (WBS 1.12)

계획서 5.11의 부팅 타임라인입니다. 부팅 단계마다 "커널이 시작된 뒤 몇 초"에 도착했는지 기록하고, 관리 API(`GetBootTimeline`, 읽기 권한)와 `nokctl boot-timeline`으로 봅니다.

```text
STAGE            AT    +DELTA  DETAIL
kernel       0.000 s
init.start   0.412 s  +0.412 s
state.done   0.880 s  +0.468 s  disk
network.up   1.950 s  +1.070 s  eth0 10.0.2.15/24
booted 2026-12-09 10:00:01 UTC by the node clock, boot id 3f2a…
```

| 단계 | 시점 | 기록 |
|---|---|---|
| `firmware` | 펌웨어가 ACPI FPDT로 알려 준 시간. 펌웨어가 알려 줄 때만 있음 | nokd |
| `kernel` | 커널 시작 (0초, 기준점) | - |
| `init.start` | nok-init 시작 | nok-init |
| `init.mounts` | 기본 마운트 끝 | nok-init |
| `state.done` | `/var` 준비 끝. 내용은 `disk`, `memory: 이유`, `reboot` | nok-init |
| `nokd.start` | nokd가 이번 부팅에서 처음 시작 | nokd |
| `config.loaded` | 머신 설정을 읽고 호스트 이름 적용 | nokd |
| `network.up` | 첫 주소를 받음 | nokd |
| `time.sync` | 첫 시간 동기화 | nokd |
| `api.open` | 관리 API가 열림 | nokd |

- **시계:** `CLOCK_BOOTTIME`을 씁니다. SNTP가 벽시계를 옮겨도 바뀌지 않습니다. 벽시계 기준 부팅 시각은 조회할 때 계산하고, 시간을 맞춘 뒤에만 보여 줍니다.
- **전달:** nok-init과 nokd가 각자 `/run/nok/boot/init`, `/run/nok/boot/nokd`에 한 줄에 한 단계씩(`이름 나노초 내용`) 원자적으로 씁니다. 같은 단계는 처음 기록만 남아서, nokd가 다시 시작돼도 처음 시각이 유지됩니다. `/run`에 있으므로 이번 부팅 기록만 남습니다.
- **이름은 API의 일부입니다.** 바꾸지 않고, 새 단계는 새 이름으로 더합니다. 컨테이너 런타임 준비(Phase 2), kubelet 시작과 노드 Ready(Phase 3)가 더해질 자리입니다.
- **아직 없는 것:** Prometheus 메트릭은 Phase 5에서 더합니다. 이전 부팅의 기록(예: STATE를 늘리느라 한 번 더 재부팅한 경우)은 남지 않습니다.
- **시험:** `cargo xtask test vm`이 VM 밖에서 `nokctl boot-timeline`으로 단계가 모두 순서대로 있는지 확인합니다. 디스크 부팅은 nokd 로그의 `boot stage` 줄을 확인하고, 시각을 CI 로그에 남깁니다. 시각 자체는 판정하지 않습니다.

### 부팅 반복 시험 (WBS 1.13)

Phase 1 완료 기준(G1) "부팅 100회 반복 무실패"를 확인합니다. KVM이 필요하고 약 30분이 걸리므로, 서버에서 필요할 때만 수동으로 돌립니다(`boot-loop.yml`).

```sh
gh workflow run boot-loop.yml --ref <브랜치>                       # 100회 + 디스크를 키운 뒤 5회
gh workflow run boot-loop.yml --ref <브랜치> -f keep_vars=true     # 펌웨어 변수를 회차 사이에 이어 씀
gh workflow run boot-loop.yml --ref <브랜치> -f count=20           # 짧게
```

서버에서 실행하는 명령은 다음과 같습니다.

```sh
cargo xtask test boot-loop --count 100 --grown-rounds 5 --timeout-secs 60
```

- **방식:** 디스크 이미지 위의 qcow2 overlay 하나를 회차마다 QEMU를 새로 띄워 UEFI로 부팅합니다. 그래서 STATE(`/var`)가 회차 사이에 이어집니다. 100회 뒤 디스크를 64MiB 키우고 5회 더 부팅합니다.
- **설정 드라이브:** 시간 서버를 시험용 서버로 바꾸는 설정 드라이브를 함께 붙입니다. 인터넷 상태와 상관없이 결과가 나오게 하기 위해서입니다.
- **성공 조건:** 회차마다 60초 안에(디스크를 키우는 회차는 120초) 콘솔에 다음이 순서대로 나와야 합니다.
  - `root is erofs (ro)`
  - `/var`가 디스크에 있음 (1회차만 포맷하고, 그 뒤로는 포맷하면 실패)
  - nokd의 `boot stage network.up`, `boot stage time.sync`
  - 패닉, `/var is in memory` 같은 문구가 없어야 합니다.
- **끝내는 방법:** 매 회차 QEMU를 강제로 끕니다(전원 차단). 회차마다 0~2초 사이로 끄는 때를 바꿉니다. 설정 드라이브로 인증서를 넣으면 nokctl로 정상 종료시킬 수 있지만(#48), 반복 시험은 아직 그렇게 하지 않습니다. 정상 종료 경로는 `test vm`이 확인합니다.
- **STATE 확인:** 끝난 뒤 STATE 파티션을 overlay에서 꺼냅니다. UUID가 1회차와 같은지(다시 포맷되지 않음) 보고, 저널을 재생한 뒤 `e2fsck -fn`이 깨끗한지 봅니다.
- **결과:** `target/xtask/boot-loop/`에 남고, Actions 아티팩트 `boot-loop`로 올라갑니다. 요약 표는 실행 요약에도 붙습니다.
  - `boot-loop.csv`: 회차별 결과와 단계 시각
  - `boot-loop.md`: 단계별 p50·p95·p99·최대값. 1회차(포맷)는 따로 보이고, 디스크를 키운 회차는 통계에서 뺍니다. `host: nok-init`은 QEMU 시작부터 nok-init까지 밖에서 잰 시간이라 펌웨어 시간이 들어 있습니다.
  - 1회차와 실패한 회차의 콘솔 로그
- **실패 처리:** 한 회차가 실패해도 끝까지 돌고, 실패 수를 보고한 뒤 실패로 끝납니다.
- **멈춘 회차 진단:** 시간을 넘긴 회차는 끄기 전에 QMP로 QEMU 상태, CPU 레지스터(`info registers -a`), 디스크 목록을 묻고 화면을 캡처합니다(`qmp-NNN.log`, `screen-NNN.ppm`). 그 회차를 시작할 때와 끝났을 때의 펌웨어 변수(`vars-NNN-before.fd`, `vars-NNN-after.fd`)도 남깁니다.
- **펌웨어 변수:** 기본은 회차마다 OVMF 변수 파일을 처음 상태로 새로 복사합니다. `--keep-vars`를 주면 실제 기계처럼 회차 사이에 이어 씁니다.
  - 이어 쓰면 OVMF 변수 저장소가 약 63회 부팅 뒤 가득 차고, 64·65회차에서 펌웨어가 저장소를 정리하느라 60초 넘게 멈춥니다. 커널은 시작도 하지 않습니다.
  - 그래서 기본값에서는 이 펌웨어 문제를 빼고 NokOS의 부팅만 셉니다. 원인은 따로 이슈로 추적합니다.

### 컨테이너 런타임 (WBS 2.8)

`nok-runtime`은 컨테이너를 만들고, 시작하고, 멈추고, 지웁니다. 구조는 [ADR-004](adr/004-OCI-런타임-구현.md)를 따릅니다.

- **설정:** OCI `config.json`의 부분집합입니다(`nok_runtime::config`). 필드 이름은 OCI와 같고, 우리가 구현하지 않은 필드가 있으면 읽을 때 오류가 납니다. 모르는 보안 설정을 조용히 무시하지 않기 위해서입니다.
- **만드는 과정:**
  1. nokd(멀티스레드)가 `/run/nok/containers/<id>/config.json`을 쓰고, 도우미 `nokd runtime-init <dir> <cgroup>`을 실행합니다.
  2. 도우미(스레드 하나)는 cgroup(기본 `/sys/fs/cgroup/nok/<id>`)에 들어가고, namespace를 나눈 뒤 fork합니다.
  3. 컨테이너 init이 다음을 준비합니다.
     - `/dev` tmpfs와 장치, 설정의 마운트
     - `pivot_root`, 읽기 전용 루트, 호스트 이름
     - 실행 파일이 있는지 확인
  4. 준비가 끝나면 `exec.fifo`에서 시작을 기다립니다.
- **루트 안 경로:** `openat2(RESOLVE_IN_ROOT)`로 열고 `/proc/self/fd/N`에 마운트합니다. 그래서 이미지 안의 심볼릭 링크가 마운트를 루트 밖으로 보낼 수 없습니다.
- **호출자 조건:** child subreaper여야 합니다(ADR-007). 도우미가 끝나면 init이 호출자의 자식이 되고, 호출자가 `wait`로 종료 상태를 거둡니다.
- **오류:** 준비 단계의 실패(예: 실행 파일 없음)는 `error` 파일로 nokd에 돌아오며, 컨테이너 stderr에는 섞이지 않습니다. 시작 뒤 exec가 실패하면 종료 코드는 127입니다.
- **API:** `create`, `start`, `kill`, `wait`, `stop`, `delete`, `status`. 모두 동기 함수라 nokd는 `spawn_blocking`으로 부릅니다.
- **`stop`:** SIGTERM을 보내고, 제한 시간이 지나면 SIGKILL을 보냅니다. namespace의 PID 1은 처리기가 없으면 SIGTERM을 무시합니다.
- **아직 없는 것:**
  - 상태 저장과 nokd 재시작 복구(2.11)
  - 기존 namespace에 들어가기(Phase 3)
- **시험:** `cargo xtask test vm`의 `runtime` 사례에서 확인합니다.
  - `pivot_root`는 initramfs 위에서 동작하지 않으므로, 시험용 `/init`(nok-init example `tmpfs-root`)이 루트를 tmpfs로 옮긴 뒤 nok-init을 실행합니다.
  - nok-runtime example `vm-check`가 nokd 대신 돌며, 컨테이너 안 상태와 각 동작을 확인합니다.
- **fd 정리:** 컨테이너 init은 exec 직전에 3번 이상 fd에 CLOEXEC를 겁니다(`close_range`). 그래서 호출자가 무엇을 흘렸든 컨테이너는 표준 입출력만 받습니다.

### Pod 샌드박스 (WBS 3.5)

pause 프로세스 없이 namespace 파일을 bind mount해 고정합니다(ADR-006, #94 결정 3).

- **만들기:** nokd가 `/run/nok/sandboxes/<id>/spec.json`을 쓰고 도우미를 샌드박스 모드(`nokd runtime-init sandbox <dir>`)로 실행합니다. 도우미는 net·ipc·uts를 `unshare`하고, 호스트 이름, `lo`(rtnetlink 요청 한 번), namespace sysctl을 설정한 뒤 `/proc/self/ns/<종류>`를 `<dir>/ns/<종류>`에 bind mount하고 끝납니다. 남는 프로세스가 없습니다.
- **host 모드:** hostNetwork면 net과 uts(호스트 이름 포함)를, hostIPC면 ipc를 만들지 않습니다.
- **전파:** `/run/nok/sandboxes`는 자기 자신에 bind한 private 마운트라 고정 파일이 다른 mount namespace로 퍼지지 않습니다.
- **기록:** `<dir>/sandbox.json`(원자적 쓰기). nokd가 다시 시작하면 다시 읽고, 기록이 없는 디렉터리는 지웁니다. 재부팅하면 `/run`과 함께 사라집니다.
- **CRI:** `RunPodSandbox`·`StopPodSandbox`·`RemovePodSandbox`·`PodSandboxStatus`·`ListPodSandbox`. 중지·삭제는 여러 번 불러도 됩니다. ID는 64자리 16진수이고, 겹치지 않는 앞부분으로도 찾습니다.
- **거부:** shareProcessNamespace(PID `POD`, 아직 지원 안 함), user namespace, TARGET 모드, 평범한 절대 경로가 아닌 `cgroup_parent`, namespace에 속하지 않거나 그 namespace가 호스트 것인 sysctl.
- **Pod 네트워크 (3.10):** Pod 네트워크 샌드박스를 만들면 nokd가 3.6 CNI 실행기로 `/etc/cni/net.d`의 설정을 ADD하고(`eth0`, `CNI_ARGS`에 Pod 이름·네임스페이스·UID, 호스트 포트는 `portMappings`), 받은 주소를 `PodSandboxStatus`에 돌려줍니다. 실패하면 DEL 뒤 namespace까지 지웁니다. 중지 때 DEL하고, DEL이 실패하면 중지도 실패라 kubelet이 다시 시도합니다. `NetworkReady`는 CNI 설정이 있을 때(1.1 플러그인이면 STATUS까지 통과할 때) 참입니다. hostNetwork 샌드박스는 CNI를 부르지 않습니다.
- **기타 (3.10):** `UpdateRuntimeConfig`의 Pod CIDR은 기록만 합니다(주소는 CNI 플러그인이 정함). rootfs의 `/etc/hosts`는 nokd가 부팅 때 쓰는 `/run/nok/hosts`(localhost, 호스트 이름은 127.0.1.1)로 가는 링크입니다. kubelet이 hostNetwork Pod에 이 파일을 복사합니다.
- 컨테이너 합류는 아래 "CRI 컨테이너 RPC (WBS 3.8)".
- **시험:** `cargo xtask test vm`의 `runtime` 사례(`sandbox`, `sandbox host and failure`). 단위 시험은 가짜 백엔드로 RPC 동작을 확인합니다.

### kubelet (WBS 3.9)

rootfs의 `/usr/bin/kubelet`은 공식 소스를 CGO 없이 빌드한 정적 바이너리입니다(ADR-019). 머신 설정에 `cluster:`가 있을 때만 뜹니다(ADR-021).

| 단계 | 누가 | 무엇을 |
|---|---|---|
| 1 | nokd | 설정을 읽은 뒤 `/etc/kubernetes/pki/ca.crt`, `/run/nok/kubelet/bootstrap-kubeconfig`(0600, 토큰), `/run/nok/kubelet/config.json`(KubeletConfiguration), 마지막으로 `/run/nok/kubelet/args`를 씀. 로그: `kubelet settings written` |
| 2 | nok-init | `args`가 생길 때까지 2초마다 확인(`kubelet waits for /run/nok/kubelet/args`를 한 번 남김). 생기면 그 줄들을 인자로 kubelet 시작. 죽으면 nokd처럼 재시작, 종료 때는 nokd보다 먼저 멈춤 |
| 3 | kubelet | CRI 소켓 `/run/nok/cri.sock`에 붙어 `RuntimeConfig`(cgroupfs)·`Version`·`Status`를 부름. 부트스트랩 토큰으로 클라이언트 인증서를 받아 `/etc/kubernetes/kubelet.conf`·`/var/lib/kubelet/pki`(STATE)에 둠 |

- KubeletConfiguration에 `cgroupDriver`는 없습니다. 런타임이 `RuntimeConfig`로 알립니다.
- 인증서를 5분 안에 받지 못하면 kubelet이 끝나고 nok-init이 다시 띄웁니다.
- **시험:** `cargo xtask test vm`의 `disk-kubelet` 사례. 없는 API 서버 주소로 설정하고, kubelet이 세 RPC를 부르는 로그와 토큰이 콘솔에 없는지 확인합니다. 클러스터 합류(노드 Ready)는 3.10입니다.

### CRI 이미지 RPC (WBS 3.7)

nok-image(2.4~2.6)의 저장소 위에서 답합니다(#105).

- **공유:** nokd가 이미지 저장소·풀린 레이어·레지스트리 클라이언트를 한 번만 열어 디버그 컨테이너와 CRI가 함께 씁니다. nok-init 밖에서 실행한 nokd에는 이미지 서비스가 없습니다(`Unimplemented`).
- **ID와 찾기:** 이미지 ID는 설정 다이제스트(`sha256:…`)입니다. 전체 ID, 이름(`nginx` = `docker.io/library/nginx:latest`, `이름@레지스트리 다이제스트`), 겹치지 않는 ID 앞부분 순서로 찾습니다. 같은 ID의 이름은 `Image` 하나로 묶습니다.
- **`PullImage`:** 레이어를 받고 풀기까지 합니다(동시에 2개). kubelet 자격 증명은 `username`·`password`나 `auth`(base64)만 받고, 토큰만 있으면 거부합니다. 자격 증명은 레지스트리 자신에만 보내고 미러에는 보내지 않습니다.
- **`RemoveImage`:** 그 ID의 이름을 모두 지운 뒤 GC를 돌립니다. 없는 이미지도 성공입니다.
- **GC:** 남은 이름이 쓰지 않는 블롭과 풀린 레이어를 지웁니다. 컨테이너는 루트 파일시스템을 마운트하기 전에 `/var/lib/nok/containers/<id>/lowers`에 레이어 목록을 적고, 그 레이어는 남깁니다. 목록이 없는 컨테이너가 있으면 그 회차에는 레이어를 지우지 않습니다. 받기·풀기·루트 준비는 `Store::gc_lock`을 공유로, GC는 독점으로 잡습니다.
- **`ImageFsInfo`:** 이미지 파일시스템 하나(마운트 지점 `/var/lib/nok/images`). 사용량은 이미지 저장소와 컨테이너 쓰기 계층의 du(마운트를 넘지 않음)이고 30초 동안 재사용합니다.
- **시험:** 단위 시험(저장소에 직접 넣은 이미지로 RPC), 서버에서 `cargo xtask test cri`가 xtask 레지스트리로 `crictl pull`·`images`·`inspecti`·`imagefsinfo`·`rmi`를 확인합니다.

### CRI 컨테이너 RPC (WBS 3.8)

`CreateContainer`·`StartContainer`·`StopContainer`·`RemoveContainer`·`ListContainers`·`ContainerStatus`(#108).

- **구조:** nok-cri `containers`가 기록·변환·RPC를 맡고, 실행은 `Backend` trait로 nokd의 노드(`containers::cri`)가 합니다. 디버그 컨테이너와 런타임·감시 스레드·overlay·로그 복사를 함께 씁니다. 관리 API(`nokctl ps` 등)는 CRI 컨테이너를 보이지도 건드리지도 않습니다.
- **기록:** `/run/nok/cri/containers/<id>/container.json`을 런타임 생성 전에 씁니다. 같은 디렉터리에 `resolv.conf`(샌드박스 설정의 DNS)와 `hostname`이 있고 컨테이너에 bind됩니다. 재시작 때 기록이 있는 컨테이너는 CRI 것이고, 컨테이너가 없는 기록은 지웁니다.
- **변환(순수 함수, 퍼징 대상):** 명령은 kubelet 규칙(`command`가 이미지 Entrypoint를, `args`가 Cmd를 대신함), env는 이미지 위에 요청, 사용자는 `run_as_*` 또는 이미지 `User`(이름은 이미지의 `/etc/passwd`·`/etc/group`을 루트 밖으로 나가지 않고 읽어 찾음, 속한 그룹을 보조 그룹에 더함).
- **namespace:** net·ipc·uts는 샌드박스 고정 파일에 `setns`로 합류(`Namespace.path`), host 모드면 없음. pid는 컨테이너마다(hostPID면 없음), mnt·cgroup은 새로. cgroup은 `<cgroup_parent>/<id>`.
- **마운트:** containerd 기본값, kubelet 마운트(`rbind`, `ro`, `rprivate`·`rslave`; 같은 자리의 기본값을 대신함, 없는 호스트 디렉터리는 만듦), 장치는 bind. `rslave`가 있으면 루트도 rslave(runc와 같음).
- **보안:** privileged면 capability 전부, seccomp·가린 경로 없음, 호스트 `/dev`, 쓰기 가능한 `/sys`. 아니면 기본 14개에 추가·삭제(`ALL` 포함), seccomp `RuntimeDefault`·`Unconfined`, kubelet이 준 가린·읽기 전용 경로.
- **거부:** 양방향(`rshared`) 전파, 이미지 볼륨, ID 매핑 마운트, `recursive_read_only`, seccomp `Localhost`, ambient capability, 0이 아닌 hugepage 제한, PID `TARGET`, CDI 장치.
- **Stop:** CRI `stop_signal` → 이미지 `StopSignal` → SIGTERM, 시간 제한 뒤 SIGKILL, 끝날 때까지 기다립니다. `StopPodSandbox`는 남은 컨테이너를 죽이고, `RemovePodSandbox`는 컨테이너도 지웁니다.
- **로그:** `<log_directory>/<log_path>`에 2.12 방식으로 씁니다. `stdin`이면 입력 파이프를 만듭니다(아래 3.11). `tty`는 아직 pty 없이 파이프입니다.
- **알려진 한계:** `oom_score_adj`(3.12), Pod 안 `/dev/shm` 공유 없음, 장치 cgroup 제한 없음.
- **시험:** 단위 시험(변환, 가짜 백엔드로 만들기~삭제·재시작), VM `runtime` 사례 `sandbox join`, crictl `ps -a`.

#### AppArmor 정책 설치

[ADR-025](adr/025-AppArmor-프로필-적용.md)에 따라 기본 이미지는 운영 정책 묶음 없이 부팅합니다. 관리자가 승인한 정책을 쓰려면 대상 커널의 기능 ABI로 미리 컴파일한 `policy.bin`과 UTF-8 `manifest.json`을 준비합니다. manifest는 `version`(1), `kernel_release`(대상 커널 릴리스), `policy_abi`(커널이 지원하는 정수 버전), `sha256`(`sha256:<소문자 64자리>`), `default`(기본 프로필 이름), `profiles`(적재할 프로필 이름 배열)를 담습니다. 정책은 루트 AppArmor namespace에 있는 버전명 프로필을 enforce 모드로 정의합니다. 호스트 프로그램 경로에 자동으로 붙는 정책 대신 CRI에서 이름으로 선택할 정책을 배포합니다.

빌더의 `/src`에서 접근할 수 있는 디렉터리를 지정합니다.

```sh
cargo xtask builder run env NOK_APPARMOR_BUNDLE=/src/target/approved-apparmor cargo xtask disk
```

두 파일은 생성한 읽기 전용 이미지의 `/usr/share/nokos/apparmor`에 들어갑니다. nokd가 처음 부팅할 때 커널 릴리스, 정책 ABI, SHA-256을 확인해 적재합니다. 묶음을 넣으면 생략된 컨테이너 프로필과 명시적 RuntimeDefault가 `default`를 사용합니다. Localhost는 묶음의 enforce 프로필만 선택하고, 명시적 Unconfined와 privileged에는 런타임이 새 라벨을 부과하지 않습니다. 프로세스가 없는 sandbox는 Unconfined를 받아들입니다.

nokd 재시작 시 같은 부팅의 번들 기록과 커널 프로필을 사용합니다. 정책이 없거나 달라지면 해당 정책이 필요한 Create와 Exec이 실패하며, 기존 컨테이너 조회·종료·삭제는 계속 제공됩니다. 첫 부팅의 적재가 끝나기 전에 nokd가 종료돼 기록 없이 프로필만 남았다면 재부팅해 다시 적재합니다. 묶음 갱신은 워크로드를 drain한 뒤 승인된 이미지로 재부팅합니다.

`cargo xtask test vm`의 `cri-apparmor` 부팅은 고정된 시험 parser와 glibc를 사용해 프로필을 컴파일하고, 실제 CRI·커널의 라벨·쓰기 허용/거부·복구를 검증합니다. parser·시험용 라이브러리는 시험 initramfs에 포함됩니다. cri-tools 적합성은 별도의 전체 137개 시험으로 기록합니다.

### CRI 컨테이너 자원 변경 (WBS 3.12)

`UpdateContainerResources`(#126)는 ADR-003의 cgroup v2 파일을 통해 생성 또는 실행 중인 컨테이너를 갱신합니다.

- 생성과 같은 CRI→OCI 변환을 사용합니다. 0과 빈 문자열은 미지정이고, CPU quota와 메모리 제한의 -1은 `max`입니다. quota나 period 하나만 주면 현재 `cpu.max`의 나머지 값을 유지합니다. swap은 OCI와 같은 메모리+swap 합계이며 합계에서 메모리 제한을 뺍니다. NokOS 커널에 swap이 없으므로 swap 0에 해당하는 요청만 수용합니다.
- `unified`는 지정한 파일의 값을 우선합니다. 갱신에서는 이전 값을 다시 쓸 수 있는 제한 파일만 받습니다(`cpu.max`, `cpu.weight`, `cpu.max.burst`, `cpuset.cpus/mems`, `memory.max/low/high/min/swap.max/oom.group`, `pids.max`). 명령·통계 파일, Windows 자원, 갱신용 annotations, 0이 아닌 hugepage 및 `oom_score_adj`는 거부합니다.
- ID 해석은 다른 CRI 컨테이너 RPC와 같습니다. 종료됐거나 이미 삭제된 컨테이너는 갱신할 수 없습니다. nokd의 컨테이너 테이블 잠금 아래 상태 확인과 파일 갱신을 수행합니다.
- 모든 대상 파일을 읽고 이전 값을 준비한 뒤 쓰며, 실패하면 앞선 변경을 역순 복구합니다. 메모리 상한은 마지막에 씁니다. cgroupfs는 여러 파일의 원자적 변경을 제공하지 않으므로 순간적인 중간 상태, 메모리 회수·OOM, nokd 강제 종료 또는 복구 실패까지 되돌리는 것은 보장하지 못합니다. 복구 실패도 RPC 오류에 포함합니다.
- 현재 제한의 원천은 살아 있는 컨테이너 cgroup입니다. 초기 OCI `config.json`은 시작·exec 설정이고 CRI 기록에는 자원 값이 없습니다. 기존 형식을 유지하며 재시작 때 원래 제한을 재적용하지 않습니다. `ContainerStatus.resources` 보고와 process-level OOM 점수 수정은 별도 작업이 필요합니다.
- 시험은 단위 시험과 VM `cri-stats`에서 실제 CRI 소켓을 사용합니다. CPU·메모리·cpuset 변경 전후 값, 부분 갱신, 제한 해제, 미지원 요청 및 커널 쓰기 실패 시 복구를 확인합니다.

### CRI 컨테이너 로그 재열기 (WBS 3.12)

`ReopenContainerLog`(#128)는 kubelet이 현재 로그를 다른 이름으로 회전한 뒤 같은 경로에 계속 기록하도록 합니다.

- CRI 컨테이너의 자동 크기 회전은 끕니다(`Rotation::None`). 디버그 컨테이너는 기존 10MiB × 5개 회전을 유지합니다. 신규·복구 컨테이너에 동일한 정책을 적용하며 로그 경로와 파일 생성 모드(0640)는 기존 방식을 따릅니다.
- 컨테이너 ID 전체 또는 유일한 접두사를 받습니다. 빈 ID는 `InvalidArgument`, 없는 ID는 `NotFound`, 생성 상태·종료 상태·활성 로그 복사기가 없는 컨테이너는 `FailedPrecondition`입니다.
- 실제 복사 스레드가 소유한 `LogFile`을 덩어리 쓰기와 같은 잠금 아래 다시 엽니다. stdout·stderr가 모두 조용해도 처리되며, 동시 요청과 시작·정지·삭제는 노드 테이블의 잠금으로 직렬화합니다. 재열기 성공 응답 뒤에 시작하는 로그 쓰기는 새 파일로 향합니다. 요청 전 파이프에 들어간 출력도 쓰기 시점에 따라 새 파일에 들어갈 수 있습니다.
- 파일 열기에 실패하면 `Internal`을 돌려주고 이전 파일의 fd를 유지합니다. CRI 컨테이너 생성 때 처음 로그를 열지 못하면 생성 오류로 처리합니다. 복사기가 끝났다면 재열기 요청으로 파일을 새로 만들 수 없습니다.
- nokd 재시작 때 ADR-007·ADR-016의 상태 파일과 보관소를 이용해 복사기와 재열기 핸들을 함께 복구합니다. 회전 도중 nokd가 죽어도 다음 nokd는 원래 경로를 다시 엽니다. 기존 `tee` → 로그 쓰기 → 파이프 소비의 순서 및 쓰기 실패 정책은 유지합니다. 쓰기와 소비 사이 강제 종료에 따른 최대 한 덩어리 중복 가능성, 디스크 쓰기 실패에 따른 출력 유실, 요청 취소나 연결 단절로 완료 응답을 받지 못할 가능성은 남습니다.
- 단위 시험은 유휴 상태 재열기, 동시 요청, 실패 뒤 기존 파일 기록, 복사 종료, CRI·디버그 회전 정책 및 RPC 오류를 확인합니다. VM `cri-stats`는 실제 CRI 요청을 보내 회전된 파일과 새 파일의 stdout·stderr를 직접 대조하고, nokd SIGKILL 및 복구 후 재열기와 종료·삭제 오류도 확인합니다.

### CRI 스트리밍 (WBS 3.11)

`ExecSync`·`Exec`·`Attach`·`PortForward`(#113, ADR-018).

- **서버:** nokd가 CRI 서버와 함께 `127.0.0.1`의 임의 포트에 엽니다(nok-cri `streaming`). `Exec`·`Attach`·`PortForward`는 `http://127.0.0.1:<port>/<exec|attach|portforward>/<토큰>`을 돌려줍니다. 토큰은 16바이트 난수, 60초, 한 번만, 대기 중 최대 256개이고 로그에 남기지 않습니다. 세션은 동시에 128개까지.
- **프로토콜:** HTTP/1.1 upgrade 위 SPDY/3.1(필요한 프레임만, 헤더 블록은 SPDY/3 사전 zlib: 읽기 miniz_oxide, 쓰기 flate2). 하위 프로토콜은 `v4.channel.k8s.io`(exec·attach: stdin·stdout·stderr·error·resize, 종료 코드는 error 스트림의 `metav1.Status`)와 `portforward.k8s.io`(연결마다 error·data 스트림 쌍). 다른 것을 제안하면 403. WebSocket·v5는 kubelet이 바꿔 주므로 없습니다.
- **exec 도우미:** `nokd runtime-init exec <dir> <cgroup> <pid> <시작 시각> <tty|pipes> <명령>...`. 컨테이너 init의 pidfd로 namespace 전부에 한 번에 `setns`, cgroup 합류, 컨테이너와 같은 사용자·capability·`no_new_privs`·seccomp·env·cwd로 명령을 띄우고 기다립니다. 종료 코드는 명령의 것(신호면 128+n), 시작 못 하면 126, 없으면 127(이유는 stderr). 도우미와 명령은 한 프로세스 그룹(tty 없으면 새 그룹, tty면 도우미의 세션)이고, 끝낼 때는 그룹에 SIGKILL을 보냅니다. std는 신호 마스크를 자식에 물려주므로, 도우미는 tty일 때만 SIGINT·SIGQUIT을 막고 명령을 띄우는 동안은 풉니다. tty면 `setsid` + `TIOCSCTTY`로 pty를 제어 터미널로 삼습니다.
- **Exec:** 요청한 스트림만 파이프로, tty면 pty(크기는 resize 스트림). 클라이언트가 끊으면 도우미의 그룹에 SIGKILL. 명령이 끝난 뒤 출력은 2초까지 더 읽습니다.
- **ExecSync:** 같은 도우미, `timeout`(0이면 없음)이 지나면 `DeadlineExceeded`. stdout·stderr는 각각 4 MiB까지(나머지는 읽어서 버림).
- **Attach:** 출력은 컨테이너의 CRI 로그를 붙은 순간부터 따라 읽습니다(nokd 재시작 뒤에도 같음, `P` 조각은 줄이 끝날 때 나감). 입력은 `stdin` 컨테이너의 입력 파이프에 씁니다. 파이프의 쓰기 쪽은 금고(`ctr/<id>/stdin`)에 맡겨 nokd가 죽어도 컨테이너 입력이 닫히지 않고, 재시작한 nokd가 되찾습니다. `stdin_once`면 첫 attach의 입력이 끝날 때 닫습니다. 컨테이너가 끝나거나 클라이언트가 끊으면 끝납니다.
- **PortForward:** 샌드박스 net namespace 고정 파일에 `setns`한 전용 스레드에서 `127.0.0.1:<port>`로 연결하고 소켓만 받습니다(host network면 호스트에서). 실패는 error 스트림의 글로.
- **알려진 한계:** `tty: true` 컨테이너 자체에 pty가 없음(입력은 파이프).
- **로컬에서 crictl 시험:** `cargo xtask builder run cargo xtask test cri`(Mac의 arm64 빌더에서도 돔, VM 불필요). kvm.yml을 돌리기 전에 먼저 확인합니다.
- **퍼징:** `spdy_frame`(아래 퍼징 표).
- **시험:** 단위 시험(프레임·zlib·세션·토큰·Status·resize·exec·attach·portforward·HTTP), VM `runtime` 사례 `exec`·`sandbox connect`(같은 pid namespace, tty, SIGTERM, Pod 네트워크 안 연결), `cargo xtask test cri`의 crictl `exec`·`exec -i`·`exec -it`(창 크기)·`exec --sync`(시간 제한)·`attach -i`·`port-forward`(호스트 프로세스로 흉내 낸 컨테이너, root 불필요), 클러스터 smoke의 `kubectl exec`·`kubectl port-forward`.

### 보안 기본값 (WBS 2.10)

결정과 이유는 이슈 #74에 있습니다. 설정은 OCI 필드(`process.capabilities`, `process.noNewPrivileges`, `linux.seccomp`, `linux.maskedPaths`, `linux.readonlyPaths`)이고, 지원하지 않는 값은 거부합니다.

- **기본값:** 호출자(nokd)가 채웁니다. 필드가 없으면 가장 엄격하게 동작합니다(capability 없음).

  | 항목 | 기본값 | 출처 |
  |---|---|---|
  | capability | 14개 (`Capabilities::default_set`): bounding = effective = permitted | containerd v2.4.3 `defaultUnixCaps` |
  | no_new_privs | 켬 | |
  | seccomp | `seccomp::runtime_default(caps, arch)`: 기본 EPERM, `clone3`는 ENOSYS | containerd v2.4.3 `seccomp_default.go` (Apache-2.0) |
  | 가린 경로 | `config::masked_paths(cpus)`: 12개 + CPU별 `thermal_throttle` | containerd v2.4.3 |
  | 읽기 전용 경로 | `DEFAULT_READONLY_PATHS` 5개 | containerd v2.4.3 |

- **순서 (컨테이너 init):**
  1. 설정의 마운트 뒤, `pivot_root` 전: 가린 경로(디렉터리는 빈 읽기 전용 tmpfs, 파일은 `/dev/null`), 읽기 전용 경로(자기 자신에 bind 뒤 `ro`). 없는 경로는 건너뜁니다.
  2. exec 직전: seccomp 필터를 먼저 만들어 둡니다 → bounding 집합 축소 → keepcaps를 켜고 사용자 전환 → capset → ambient → no_new_privs → seccomp 설치 → exec.
- **seccomp 필터:** seccompiler 필터는 일치·불일치 동작이 하나씩입니다. 그래서 기본 동작 필터 하나와 다른 동작마다 필터 하나를 쌓습니다. 커널은 모든 필터 중 가장 엄격한 결과를 고르므로, 규칙이 이름 붙인 호출은 그 규칙의 동작을 받고 나머지는 기본 동작을 받습니다. RuntimeDefault는 필터 2개입니다.
- **syscall 번호:** `src/seccomp/{x86_64,aarch64}.txt`. Linux v6.18 syscall 표에서 옮겼습니다(libc에는 6.5 이후 호출이 없음). 커널을 올릴 때 새 syscall이 있으면 표에 더합니다. 표에 없는 이름은 그 아키텍처에 없는 호출로 보고 건너뜁니다(runc와 같음).
- **알려진 차이 (#74 결정 3):** seccompiler의 `apply_filter`는 no_new_privs를 항상 켭니다. 그래서 seccomp가 있는데 `noNewPrivileges: false`인 설정은 거부합니다. containerd는 "allowPrivilegeEscalation: true + RuntimeDefault"에서 no_new_privs를 끄지만, NokOS는 켜므로 setuid 프로그램(ping, sudo 등)이 권한을 얻지 못합니다. Phase 3에서 문제가 되면 새 ADR로 설치를 직접 하는 방법(unsafe 1곳)으로 바꿉니다.
- **unsafe:** 없음. capability는 rustix, seccomp 설치는 seccompiler가 맡습니다.
- **시험:**
  - 단위: capability 번호, 프로필 규칙, syscall 표(리눅스에서는 libc와 대조), BPF 해석기로 필터 결과 계산.
  - VM `runtime` 사례: uid 0과 uid 1000 컨테이너에서 `Seccomp: 2`·필터 2개, `NoNewPrivs: 1`, capability 집합, AF_ALG socket과 mount가 EPERM, `/proc/interrupts`·`/proc/acpi`가 빔, `/proc/sys` 쓰기 실패, 스레드와 fork+exec 동작.
  - 2.14는 공식 이미지(nginx·redis·postgres)가 이 기본값에서 도는 것으로 확인했습니다. runc와 항목별로 대조하는 일은 하지 않았고, Phase 3의 CRI 호환 시험(critest)으로 넘깁니다.

### cgroup 제한과 통계 (WBS 2.9)

`nok_runtime::cgroup`이 맡습니다. 결정과 이유는 이슈 #68에 있습니다.

- **계층:**

  | 위치 | 누구 |
  |---|---|
  | 루트 | nok-init, nokd |
  | `/nok/<id>` | Phase 2 컨테이너(기본) |
  | `<cgroup_parent>/<id>` | Phase 3 컨테이너. 부모는 kubelet이 만든 Pod cgroup |

- **순서:** nokd가 루트부터 부모까지 `cpuset cpu memory pids` 컨트롤러를 켜고(이미 켜져 있으면 그대로), 컨테이너 cgroup을 만들고, 제한을 쓴 다음 도우미를 띄웁니다. 그래서 컨테이너는 처음부터 제한 아래에서 돕니다.
- **변환 (OCI `linux.resources` → 파일):**

  | OCI | 파일 | 규칙 |
  |---|---|---|
  | `memory.limit` / `reservation` | `memory.max` / `memory.low` | -1은 `max` |
  | `memory.swap` | `memory.swap.max` | swap − limit. 커널에 스왑이 없어 0만 받음(파일이 없으면 건너뜀) |
  | `cpu.shares` | `cpu.weight` | runc 1.3.2·crun 1.23의 2차식: 2→1, 1024→100, 2048→174, 262144→10000 ([Kubernetes 블로그](https://kubernetes.io/blog/2026/01/30/new-cgroup-v1-to-v2-cpu-conversion-formula/)) |
  | `cpu.quota`, `cpu.period` | `cpu.max` | quota -1은 `max`, period 기본 100000 |
  | `cpu.cpus`, `cpu.mems` | `cpuset.cpus`, `cpuset.mems` | `0-3,6` 형식만 |
  | `pids.limit` | `pids.max` | 0 이하는 `max` |
  | `unified` | 이름 그대로 | `memory.*`, `cpu.*`, `pids.*`, `cpuset.*`만. 마지막에 써서 위의 값을 덮음 |

- **OOM:** 항상 `memory.oom.group = 1`(`unified`로 끌 수 있음)이라 OOM이면 컨테이너 전체가 죽습니다. `wait`가 SIGKILL 종료를 보면 `memory.events`의 `oom_kill`을 읽어 `Container::oom_killed()`를 정합니다. cgroup을 지우기 전에 읽어야 합니다.
- **API:** `Runtime::update`(실행 중 제한 바꾸기, Phase 3 `UpdateContainerResources`), `Runtime::stats`(`memory.*`, `cpu.stat`, `pids.*`, PSI).
- **해석기:** `cgroup::parse`의 세 함수(값 하나, "키 값" 줄, PSI)는 바이트를 받아 `Result`만 돌려줍니다. 입력 64KiB, 512줄 한도. 퍼징 대상 `cgroup_stats`입니다(2.7). 일반 시험에서는 `tests/noise.rs`가 무작위 입력을 넣습니다.
- **뒤로 미룬 것:** `io.*`(2.2의 BLK_DEV_THROTTLING 뒤), hugetlb, devices, 남은 cgroup 정리(2.11, 목록 함수 `cgroup::children`만 있음), OOM 실시간 알림(2.11).
- **시험:** 파일을 읽고 쓰는 부분도 일반 파일 연산이라, 단위 시험이 cgroup처럼 만든 임시 디렉터리에서 돕니다. VM `runtime` 사례는 제한 파일, `update`, 통계, 메모리 32MiB 초과 시 OOM 종료, CPU 20%에서 사용량 약 0.2초와 throttle, `pids.max` 8에서 fork `EAGAIN`을 확인합니다.

### 보관소 (WBS 2.3)

nokd가 죽었다 다시 떠도 컨테이너의 출력 파이프와 종료 코드를 잃지 않게, nok-init이 이를 맡아 둡니다. 설계는 [ADR-016](adr/016-nok-init-보관소-프로토콜.md)을 따릅니다.

- **통로:**
  - nok-init은 nokd를 띄울 때마다 `SOCK_SEQPACKET` 소켓 한 쌍을 새로 만듭니다. 경로가 없으므로 다른 프로세스는 접속할 수 없습니다.
  - nokd 쪽 끝은 CLOEXEC만 풀어 넘기고, 그 번호를 `NOK_INIT_FD`로 알립니다.
  - **ADR-016과 다른 점:** ADR은 fd 3으로 고정한다고 했지만, 번호를 고정하지 않습니다. 고정하려면 `pre_exec`에서 unsafe dup2가 필요하기 때문입니다(#59 결정 1).
- **메시지:** `nok_common::init_proto`. 해석기는 panic이 없고 퍼징 대상입니다(2.7).
- **nok-init (`vault`, `channel`):**
  - 키별 fd, 종료 기록, 한도(키 4,096 / fd 8,192 / 종료 기록 4,096)를 관리합니다.
  - 논블로킹으로 깨어날 때마다 메시지를 최대 32개 처리합니다.
  - 잘못된 메시지에는 ERR를 보내고 받은 fd를 닫습니다. 64번이면 연결을 닫습니다.
  - 긴 응답은 보낼 위치를 기억했다가 이어서 보냅니다.
  - 열린 파일 한도를 16,384로 올립니다.
- **종료 기록:** 서비스가 아닌 자식을 회수할 때 `WNOWAIT`로 먼저 들여다보고 `/proc/<pid>/stat`의 시작 시각을 읽습니다(`nok_common::proc_stat`). nokd는 (pid, 시작 시각)이 둘 다 같을 때만 자기 컨테이너로 보고, 받은 기록은 모두 ACK합니다.
- **nokd (`nok_runtime::vault`):**
  - 시작하자마자 소켓을 가져가 CLOEXEC를 켜고, HELLO로 보관량을 로그에 남깁니다.
  - 이것으로 컨테이너를 되찾는 일은 아래 [컨테이너 감독](#컨테이너-감독-wbs-211)에서 합니다.
- **unsafe (사람 리뷰어 1명 승인 + 다른 AI 리뷰 1회, AGENTS.md):**
  - `nok_runtime::vault::VaultClient::from_env`: 받은 번호를 `OwnedFd`로 바꿈. 그 전에 `/proc/self/fd`로 열린 소켓인지 확인하고, 한 번만 가져갑니다.
  - nok-runtime init의 `close_range`
- **시험:**
  - 단위: 메시지와 `/proc` 해석기, 보관소 상태
  - 소켓 시험: Linux에서만 돕니다.
  - VM `runtime` 사례: `runtime-check`가 컨테이너 파이프를 보관소에 넣고 스스로 SIGKILL합니다. 다시 뜬 뒤 그 파이프와 종료 코드 7을 되찾는지, 잘못된 사용에도 nok-init이 fd를 남기지 않는지 확인합니다.

### 컨테이너 감독 (WBS 2.11)

nokd를 강제로 끝내고 다시 띄워도 컨테이너는 계속 돌고, 새 nokd가 그 컨테이너를 다시 찾습니다. 결정과 이유는 이슈 #78, 바탕은 [ADR-007](adr/007-컨테이너-감독.md)과 [ADR-016](adr/016-nok-init-보관소-프로토콜.md)입니다.

| 단계 | 컨테이너의 부모 | 종료 코드를 얻는 곳 |
|---|---|---|
| nokd가 만든 컨테이너 | nokd (시작할 때 child subreaper가 됨) | `waitid(P_PIDFD)` |
| nokd가 죽은 동안 | nok-init | nok-init가 회수하며 기록 |
| 새 nokd가 입양한 컨테이너 | 여전히 nok-init | pidfd로 끝을 보고, 보관소 `EXITS`에서 (pid, 시작 시각)으로 찾음 |

- **상태 파일:** `/run/nok/state/containers/<id>.json` (`nok_runtime::state`).
  - JSON, `version: 1`. id, pid, 시작 시각, 만든·시작한·끝난 시각, cgroup 경로, 상태, 종료(`{"code":n}`, `{"signal":n}`, `"unknown"`), OOM 여부, 보관소 키.
  - 만들 때·시작할 때·끝날 때 원자적으로 쓰고, 삭제할 때 맨 마지막에 지웁니다.
  - 해석기는 64KiB 한도, 버전, 필드 모순을 확인하고 panic이 없습니다. 퍼징 대상 등록은 2.7입니다.
- **복구 (`Runtime::recover`, nokd 시작 때 한 번):**
  1. 상태 파일을 읽고, 보관소에서 종료 기록과 맡긴 fd를 받습니다.
  2. 컨테이너마다 `pidfd_open`을 **먼저** 하고 시작 시각을 비교합니다. 맞으면 그 pidfd는 기록된 바로 그 프로세스입니다.
  3. 판단 표(`nok_runtime::recover::decide`): 살아 있으면 입양, 기록이 있으면 그 종료 코드, 막 끝났는데 기록이 없으면 2초까지 다시 묻고, 그래도 없으면 `unknown`(CRI에서는 255).
  4. 상태 파일 없는 `/nok/<id>` cgroup, `/run/nok/containers/<id>`, 보관소 키 `ctr/<id>/…`는 지웁니다. 깨진 상태 파일의 컨테이너는 건드리지 않습니다.
- **종료 기록 ACK:** 상태 파일에 반영한 뒤에 ACK합니다. 아직 끝나지 않은 다른 컨테이너의 기록만 남기고, 나머지(컨테이너가 아닌 고아 프로세스)는 지웁니다.
- **보관소 키:** `Runtime::keep`이 fd를 `ctr/<id>/<이름>`으로 맡기고 상태에 적습니다. 복구 때 되찾은 fd는 `Recovered::kept`로 돌려줍니다. 출력 파이프는 아래 "컨테이너 로그"를 보세요.
- **nokd:** 감시 스레드 하나(`nokd::containers::watch`)가 입양한 컨테이너와 nokd가 만든 컨테이너의 pidfd를 모두 `poll`로 기다립니다(2.13에서 바꿈). tokio `AsyncFd` 등록은 1.54부터 unsafe라서 쓰지 않습니다.
- **시험:**
  - 단위: 상태 파일 왕복·고정 형식·깨진 입력, 저장소, 판단 표의 모든 칸, 남겨 둘 종료 기록
  - VM `recover` 사례: `recover-check`가 컨테이너 넷(계속 도는 것, 곧 코드 7로 끝나는 것, 시작하지 않은 것, 상태 파일 없는 것)을 남기고 스스로 SIGKILL합니다. 다시 뜬 진짜 nokd가 둘을 입양하고, 코드 7을 보관소에서 받고, 남은 cgroup·디렉터리를 지우고, 입양한 컨테이너가 끝나면 코드 9를 기록하는지 확인합니다.

### 컨테이너 로그 (WBS 2.12)

컨테이너의 표준 출력·오류를 CRI 로그 형식으로 씁니다(`nok_runtime::log`). 결정과 이유는 이슈 #81입니다.

| 항목 | 내용 |
|---|---|
| 한 줄 | `2026-12-16T01:02:03.123456789Z stdout F 내용`. 시각은 UTC 나노초 9자리. `F`는 줄 끝, `P`는 같은 스트림의 다음 항목으로 이어짐 |
| 나누기 | 16KiB(containerd 기본)를 넘는 줄은 `P`로 나눔. 읽은 덩어리 끝의 반쪽 줄은 기다리지 않고 바로 `P`로 씀 |
| 위치 | Phase 3: kubelet이 준 경로. Phase 2 `nokctl run`: `/var/log/pods/nok-debug_<id>_<id>/<id>/0.log` (`log::debug_log_path`) |
| 회전 | 기본 10MiB × 5개(kubelet 기본값). `0.log` → `0.log.1` … `0.log.4`, 오래된 것부터 `rename`. 한 항목은 한 파일 안에만. Phase 3에서는 kubelet이 회전하므로 `Rotation::None`과 `LogFile::reopen` |
| 읽기 | `log::tail(경로, n)`: 회전된 파일까지 거슬러 마지막 n줄. `log::Follow`: tail 바로 뒤부터 블로킹 없이 이어 읽고 회전을 따라감. `P` 조각은 스트림별로 한 줄로 합침 |

- **쓰는 순서 (nokd, 2.13에서 연결):**
  1. `log::pipes()`: stdout·stderr 파이프, 버퍼 1MiB(`F_SETPIPE_SZ`, ADR-016)
  2. `Runtime::create`에 쓰는 쪽을 넘김
  3. `Runtime::log_to`: 읽는 쪽을 보관소 `ctr/<id>/stdout`·`stderr`에 맡기고 상태 파일에 `log_path`를 적음
  4. 블로킹 스레드에서 `nokd::supervision::start_copy`로 복사(`Output::copy_with`)
  5. `Runtime::start`
- **nokd가 죽는 순간:** 복사기는 `tee`로 파이프를 비우지 않고 덩어리(최대 64KiB)를 엿봐 로그에 쓴 **뒤에** 그만큼 파이프에서 버립니다. 그래서 잃는 것은 없고, 쓰기와 버리기 사이에 죽으면 그 덩어리가 두 번 쓰일 수 있습니다.
- **nokd가 없는 동안:** 파이프는 보관소가 열어 두므로 컨테이너는 SIGPIPE를 받지 않습니다. 1MiB가 차면 컨테이너의 쓰기가 멈추고, 다시 뜬 nokd가 `Output::recovered`로 같은 파일에 이어 쓰면 풀립니다. nokd가 없는 동안 끝난 컨테이너의 파이프도 마저 비웁니다.
- **쓰기 실패(디스크 가득 참 등):** 파이프는 계속 비워 컨테이너가 멈추지 않게 하고, 버린 바이트 수를 셉니다. nokd는 처음 실패할 때와 다시 쓰게 될 때 경고를 남깁니다.
- **시험:**
  - 단위: 시각 형식, 나누기·해석, 회전(크기·개수·번호 빈칸·파일 하나), `tail`·`Follow`, 상태 파일 `log_path`. 파이프·복사기 시험은 Linux 전용이라 노트북에서는 `cargo xtask builder run cargo test -p nok-runtime --lib log`
  - 퍼징 대상 `cri_log`
  - VM `supervise` 사례 `runtime-check: logs`: 실제 컨테이너 출력, 16KiB 넘는 줄, 64KiB × 4개 회전, `tail`
  - VM `recover` 사례: `alive`가 번호 붙은 줄 6만 개를 쓰는 사이 nokd를 SIGKILL하고, 다시 뜬 nokd가 이어 쓴 로그에서 `log-check`가 빠진 번호가 없는지 확인합니다(중복은 허용)

### 이미지 해석과 콘텐츠 저장소 (WBS 2.4)

`nok-image`는 레지스트리가 보내는 것을 읽고 검증해 저장합니다(#66). 레지스트리 접속은 2.5, 레이어 풀기는 2.6에서 합니다.

- **이미지 참조:** Docker·containerd와 같게 정규화합니다.
  - `nginx` → `docker.io/library/nginx:latest`
  - 레지스트리가 없으면 `docker.io`입니다.
  - 태그와 다이제스트가 모두 없으면 `latest`입니다.
- **매니페스트:**
  - OCI 매니페스트·인덱스와 Docker v2 schema2 매니페스트·리스트를 `parse_manifest` 하나로 읽습니다.
  - schema1, foreign 레이어, 모르는 config·레이어 형식은 거부합니다.
  - 모르는 필드는 무시합니다. 이미지는 제3자가 만들고 스펙이 확장을 허용하기 때문입니다. 런타임 설정의 `deny_unknown_fields`와 반대입니다.
- **플랫폼:**
  - linux와 이 노드의 아키텍처만 고릅니다.
  - arm64는 variant가 없거나 v8, amd64는 variant 없음을 먼저 고르고 다음이 v1입니다.
  - attestation 매니페스트와 아티팩트는 건너뜁니다.
- **config:** 실행에 필요한 필드만 읽습니다(User, Env, Entrypoint, Cmd, WorkingDir, StopSignal, Labels, `rootfs.diff_ids`).
- **한도(`nok_image::limits`):**

  | 항목 | 한도 |
  |---|---|
  | 매니페스트 | 4 MiB |
  | config | 8 MiB |
  | 레이어 수 | 128 |
  | 인덱스 항목 수 | 1,000 |
  | JSON 중첩 | 64단 |
  | 레이어 하나 | 10 GiB |
  | 문자열 목록 | 4,096개, 항목 하나 64 KiB |

- **다이제스트:** `sha256`·`sha512`만, 소문자 hex만 받습니다. 해시는 ring으로 계산합니다(rustls 때문에 이미 빌드에 있음).
- **저장소 `/var/lib/nok/images`:**
  - 배치: `layout`(버전 1), `blobs/<알고리즘>/<hex>`, `ingest/`, `refs/`
  - 쓰기: `ingest/`에 쓰면서 다이제스트와 크기를 계산합니다. 알린 크기를 넘으면 바로 거부하고, 다 맞을 때만 fsync 뒤 rename합니다.
  - 정리: 저장소를 열 때 `ingest/`를 비웁니다.
  - 이름 기록: 이름 하나에 파일 하나(`refs/<참조의 sha256>`, JSON, 원자적 교체)입니다.
  - 삭제: blob 삭제·GC·ImageFsInfo는 Phase 3에서 합니다. 지금은 `remove_ref`만 있습니다.
- **퍼징 진입점(2.7):** `Reference::parse`, `Digest::parse`, `parse_manifest`, `parse_config`. 바이트를 받아 `Result`만 돌려줍니다.
- **시험:**
  - 단위·fixture 시험. fixture는 직접 만든 JSON입니다(`crates/nok-image/tests/fixtures`).
  - 임시 디렉터리 저장소 시험
  - 무작위 입력 3만 번
  - 모두 Mac과 Linux에서 돌고, VM은 필요 없습니다.

### 레지스트리 클라이언트 (WBS 2.5)

`nok_image::registry`가 OCI distribution 규격으로 이미지를 받아 저장소에 넣습니다(#69). `nokctl pull`, 관리 API, 머신 설정 `registries:`와의 연결은 [디버그 컨테이너](#디버그-컨테이너-wbs-213)에 있습니다.

- **HTTP:**
  - 이미 빌드에 있던 hyper·rustls(ring)·tokio-rustls로 직접 짰습니다. 새 크레이트는 없습니다.
  - 요청마다 HTTP/1.1 연결을 하나씩 엽니다(연결 풀 없음).
- **TLS 루트:**
  - rootfs의 `/etc/ssl/certs/ca-certificates.crt`입니다. 빌더 이미지(Debian trixie)의 `ca-certificates` 묶음이며, 고지는 `/usr/share/licenses/ca-certificates/copyright`(MPL-2.0)에 있습니다.
  - 판은 빌더 이미지를 만든 때의 것입니다.
  - 사설 레지스트리 CA는 설정의 `extra_ca`로 더합니다.
- **받는 순서:**
  1. 태그나 다이제스트로 매니페스트를 받습니다(Accept: OCI·Docker 네 형식).
  2. 인덱스면 이 노드의 매니페스트를 고릅니다.
  3. config를 받고, `diff_ids`가 레이어 수와 맞는지 확인합니다.
  4. 레이어를 동시에 3개까지 받습니다.
  5. 이름(`set_ref`)은 맨 마지막에 씁니다. 그래서 실패한 pull은 이름을 남기지 않습니다.
- **검증:**
  - 다이제스트로 받은 매니페스트는 그 다이제스트와 맞아야 합니다.
  - 태그로 받았으면 `Docker-Content-Digest`와 맞아야 합니다.
  - blob은 저장소 ingest가 크기와 다이제스트를 확인합니다(2.4).
- **인증:**
  - 401이면 `WWW-Authenticate`를 따릅니다. Bearer면 realm에서 `service`·`scope`로 토큰을 받고, Basic이면 기본 인증을 보냅니다.
  - 토큰은 (호스트, scope)별로 메모리에만 둡니다.
  - 비밀번호와 토큰은 `Secret`으로 감싸 로그에 나오지 않습니다. 헤더도 sensitive로 표시합니다.
- **리다이렉트:**
  - 5번까지 따라갑니다.
  - 다른 호스트로 가면 `Authorization`을 보내지 않습니다. blob CDN은 서명된 URL을 씁니다.
  - HTTPS에서 평문 HTTP로 내려가는 것은 insecure로 적은 호스트만 허용합니다.
- **미러:**
  - 설정의 미러를 적힌 순서로 시도하고, 마지막에 원래 레지스트리를 시도합니다.
  - 404, 오류, 다이제스트 불일치면 다음으로 넘어갑니다. 원래 레지스트리의 404만 "없음"으로 끝냅니다.
  - `docker.io`는 `registry-1.docker.io`로 접속합니다.
- **신뢰 모델(#69 결정 4·8):**
  - 다이제스트로 받는 모든 것은 검증하므로, 미러가 내용을 바꿔도 저장되지 않습니다.
  - 다만 **태그 → 다이제스트 해석은 미러를 믿습니다**(containerd 기본과 같음). 미러를 믿을 수 없다면 다이제스트로 고정한 참조(`image@sha256:…`)를 쓰세요.
- **재시도·시간 제한:**

  | 항목 | 값 |
  |---|---|
  | 재시도 대상 | 연결 오류·5xx·429 |
  | 재시도 횟수와 대기 | 3번까지(1·2·4초). `Retry-After`는 60초까지만 따름 |
  | 연결 | 10초 |
  | 응답 머리 | 30초 |
  | 본문 정지 | 30초 동안 바이트가 없으면 끊음 |
  | 이어받기(Range) | 하지 않음 |

- **외부 입력 해석기(퍼징 진입점, 2.7):** `registry::auth`의 `parse_challenge`, `parse_token`, `parse_retry_after`
- **시험(인터넷 접속 없음):**
  - 시험 안에서 hyper 서버를 127.0.0.1에 띄웁니다. 시험용 CA는 `tests/fixtures/tls`에 있습니다.
  - 확인하는 것: 익명·Bearer·Basic, CDN 리다이렉트, 미러 대체, 재시도, 멈춘 본문, 크기 한도, 다이제스트 불일치
  - 서버 VM에서는 `ctr` 사례가 xtask의 시험용 레지스트리에서 받습니다(2.13). 실제 이미지(다이제스트 고정 + 러너 캐시)는 `apps` 사례입니다(2.14, [아래](#대표-이미지-vm-시험-wbs-214)).

### 레이어 해제와 overlayfs 스냅샷 (WBS 2.6)

`nok_image::unpack`이 레이어 blob을 디렉터리로 풀고, `nok_image::snapshot`이 그것을 컨테이너 루트로 마운트합니다(#73, ADR-005 1단계). 풀기·마운트는 Linux 전용입니다.

- **흐름:** blob → 압축 해제(`stream`) → tar 읽기(`tar`, `archive`) → 경로 판단(`path`) → 쓰기(`apply`) → 레이어 저장(`layers`) → overlay 마운트(`snapshot`)
- **압축:**
  - gzip은 `flate2`(순수 Rust 백엔드), zstd는 `ruzstd`(해제 전용)입니다. C 빌드가 없습니다(#73 결정 4).
  - gzip 멤버 여러 개, zstd 프레임 여러 개와 skippable 프레임을 받습니다.
- **tar 형식:**
  - ustar, pax 확장 헤더(`path`·`linkpath`·`size`·`uid`·`gid`·`mtime`·`SCHILY.xattr.*`), GNU long name·long link, base-256 숫자를 읽습니다.
  - 희소 파일과 다중 볼륨은 거부합니다.
  - 헤더 해석기는 직접 짰습니다. 새 크레이트가 없고, 퍼징하기 쉽습니다.
- **항목 처리:**

  | 항목 | 처리 |
  |---|---|
  | 파일·디렉터리·심볼릭 링크·FIFO | 소유자(root일 때)·권한(setuid 포함)·mtime과 함께 만듦 |
  | 하드링크 | 같은 레이어의 앞선 항목만 |
  | 문자·블록 장치 | 건너뜀(`/dev`는 런타임이 만듦) |
  | `dir/.wh.name` | `dir/name`에 문자 장치 0/0 (overlayfs 화이트아웃) |
  | `dir/.wh..wh..opq` | `dir`에 `trusted.overlay.opaque=y` |
  | 그 밖의 `.wh.` 이름 | 거부 |
  | xattr | `user.*`와 `security.capability`(root일 때)만. `trusted.*`는 버림 |

- **방어(#73 결정 2):**
  - **경로:** `..`, NUL, 255바이트 넘는 이름은 거부합니다. 앞의 `/`는 떼어 레이어 안으로 넣습니다.
  - **링크:** 모든 디렉터리를 레이어 루트 기준 `openat2(RESOLVE_BENEATH | NO_SYMLINKS | NO_MAGICLINKS | NO_XDEV)`로 엽니다. 앞 항목이 만든 심볼릭 링크를 따라 밖에 쓸 수 없습니다. 마지막 이름은 `O_NOFOLLOW`·`O_EXCL`로 만듭니다.
  - **크기:** 레이어당 풀린 크기 64 GiB, 헤더 100만 개, pax 헤더 1 MiB, 경로 4096바이트까지입니다. 풀린 바이트를 디스크에 쓰기 전에 셉니다.
  - **diff_id:** 풀린 tar 전체의 sha256이 config의 `diff_ids`와 다르면 그 레이어를 버립니다.
  - **퍼징 진입점(2.7):** `parse_header`, `parse_pax`, `path::clean`, `path::classify`
- **저장 배치:**

  ```
  /var/lib/nok/images/layers/sha256/<diff_id>/fs     풀린 레이어 (overlay lowerdir)
  /var/lib/nok/images/layers/sha256/<diff_id>/done   다 풀렸다는 표시
  /var/lib/nok/images/layers/tmp/                    푸는 중
  /var/lib/nok/containers/<id>/{upper,work,rootfs}   컨테이너별 쓰기 계층과 마운트 지점
  ```

  - 열쇠는 diff_id입니다. 압축 방식이 달라도 같은 레이어는 한 번만 풀고 이미지끼리 공유합니다.
  - `tmp/`에 풀고 확인한 뒤 syncfs → `tmp/`의 `done` 기록 → rename 순서로 완성된 레이어를 공개합니다. 공개 단계는 레이어 디렉터리의 파일 잠금으로 직렬화하며, 이전 구현에서 `done`이 없이 남은 레이어는 잠금 안에서 다시 풉니다.
  - 레이어 삭제·GC는 Phase 3입니다.
- **overlay 마운트:**
  - `fsopen("overlay")`에 `lowerdir+`로 레이어를 하나씩(위가 먼저) 더합니다. 레이어가 많아도 옵션 길이 한도(한 페이지)에 걸리지 않습니다(Linux 6.8+).
  - `fsmount`·`move_mount`로 `rootfs`에 붙입니다. 그 경로를 OCI `root.path`로 쓰며, 런타임(2.8)은 바뀌지 않습니다.
  - `remove`는 detach unmount 뒤 컨테이너 디렉터리를 지웁니다. 여러 번 해도 됩니다.
  - nokd·`nokctl run`과의 연결은 2.13입니다.
- **시험:**

  | 시험 | 어디서 | 내용 |
  |---|---|---|
  | `tests/unpack_tar.rs` | 모든 플랫폼 | 형식, 확장, 깨진 헤더, 무작위 입력 2만 번 |
  | `tests/unpack_hostile.rs` | Linux, 사용자 권한 | 경로 탈출, 링크 너머 쓰기, 하드링크 탈출, 압축 폭탄 |
  | `tests/unpack_layers.rs` | Linux, 사용자 권한 | 압축별, diff_id 불일치, 충돌 흔적, 이미지의 lowerdir 순서 |
  | VM `unpack` 사례 (`examples/unpack-check`) | 서버 VM, root | 소유자, 화이트아웃 장치와 opaque xattr, overlay 마운트, 그 위 컨테이너 실행, 삭제 |

  - 노트북(Mac)에서는 Linux 시험을 빌더 컨테이너로 돌립니다: `cargo xtask builder run cargo test -p nok-image`

### 디버그 컨테이너 (WBS 2.13)

관리 API로 컨테이너를 받고, 띄우고, 보고, 멈추고, 지웁니다(이슈 #82, ADR-011). 사용법은 [빌드·실행 가이드](guide.md#8-nokctl)에 있습니다.

| RPC | 권한 | 노드에서 하는 일 |
|---|---|---|
| `PullImage` | admin | 레지스트리 클라이언트(2.5)로 받고 레이어를 풂(2.6). 한 번에 2개. 이미지가 준비되면 한 번 답하는 스트림(요청 시간 제한 10초는 응답 머리까지만 적용) |
| `RunContainer` | admin | 저장소의 이름 → overlay rootfs(2.6) → 설정 생성 → `Runtime::create`·`start`(2.8) → 감시 등록. 받지 않은 이미지는 `FAILED_PRECONDITION` |
| `ListContainers` | reader | 표의 모든 컨테이너(재시작 뒤 입양한 것 포함) |
| `StopContainer` | admin | SIGTERM을 보내고 바로 답함. 시간(기본 10초, 최대 300초)이 지나도 같은 프로세스(pid + 시작 시각)가 돌면 SIGKILL |
| `RemoveContainer` | admin | 끝난 것만. `Runtime::delete` → rootfs 지움 → 기록 지움 |
| `ContainerLogs` | reader | 2.12의 `nok_runtime::log::Follow`로 마지막 N줄(기본 100, 최대 10,000). follow면 500ms마다 읽고, 컨테이너가 끝나면 한 번 더 읽은 뒤 끝냄. 스트림 수 한도는 노드 로그와 함께 셈 |

- **코드:** `nokd::containers`
  - `request`: 요청 검사(이슈 #82 1절 표). 잘못된 요청은 노드에 닿지 않음
  - `spec`: 이미지 config + 요청 → OCI 설정. Entrypoint + (인자 또는 Cmd), env는 요청이 키별로 덮어씀(`PATH` 기본값), 2.10 보안 기본값, containerd 기본 마운트(`/proc`, `/dev/pts`, `/dev/shm`, `/dev/mqueue`, `/sys`·`/sys/fs/cgroup` 읽기 전용), 네트워크 `none`이면 net namespace, `host`면 노드 네트워크. 호스트 이름은 ID(`_`는 `-`로)
  - `node`(Linux): 위 표의 흐름. 단계마다 실패하면 앞에서 만든 것(rootfs, 기록, 컨테이너)을 되돌림
  - `watch`(Linux): 감시 스레드 하나가 모든 pidfd와 깨우기용 eventfd를 `poll`. 새 unsafe 없음
  - `record`: `/run/nok/debug/<id>.json`(이미지, 명령, 네트워크). 런타임 상태 파일에 없는 것만, 원자적 쓰기
  - `logs`(Linux): 2.12의 `log::pipes` → `Runtime::log_to`(보관소에 맡김) → 복사 스레드(`supervision::copy_output`)로 `/var/log/pods/nok-debug_<id>_<id>/<id>/0.log`에 씀. 같은 ID의 남은 로그는 run 전에, 로그 디렉터리는 rm 때 지움
  - `registry`: 머신 설정 `registries:` → `RegistryConfig`. 미러 주소는 클라이언트 규칙으로 미리 검사
- **시작할 때:** 2.11 복구가 찾은 컨테이너(입양한 것과 끝난 것)를 표에 넣고, 어떤 컨테이너에도 속하지 않은 `/var/lib/nok/containers/<id>`(재부팅 뒤 남은 rootfs)와 기록을 지웁니다. nok-init가 띄운 nokd만 노드를 엽니다. 실패하면 로그를 남기고 컨테이너 RPC는 `UNAVAILABLE`로 답합니다.
- **CA 묶음:** 없으면(initramfs 시험) 경고하고 빈 신뢰 목록으로 엽니다. HTTPS 레지스트리는 실패하고 insecure HTTP 미러는 됩니다.
- **감사 로그:** 바꾸는 요청마다 tracing 대상 `audit`으로 user, role, remote, action(`pull`·`run`·`stop`·`remove`), object, outcome(`refused`·`requested`·`done`·`failed`), reason을 남깁니다. object는 클라이언트가 보낸 값이라 escape해서 씁니다.
- **한도:** admin이 만든 컨테이너는 노드당 32개, 인자·env 각 256개(한 항목 4 KiB), `ps`에 보이는 명령은 컨테이너당 512바이트.
- **user:** 숫자만 받습니다(`uid`, `uid:gid`). 이미지의 `User`가 이름이면 `-u`를 주라고 거절합니다. 이름 해석은 rootfs의 `/etc/passwd`를 안전하게 읽어야 해서 나중에 합니다.
- **시험:**
  - 단위: 요청 검사, 설정 생성(보안 기본값, 네트워크, user), `registries:` 파싱, 기록 파일, 감시 스레드(Linux, 빌더 컨테이너), nokctl 인자·표
  - 권한(실제 TLS, 가짜 노드): reader·operator는 `ps`만, admin은 통과. 잘못된 요청은 노드에 닿지 않음
  - VM `ctr` 사례: xtask가 호스트 127.0.0.1에 읽기 전용 레지스트리(`xtask/src/test_registry.rs`, std만)를 띄우고, `vm-check`를 `/bin/check`로 담은 이미지를 내줍니다. 노드 설정의 미러 `http://10.0.2.2:<port>`로 받아 `pull` → `run`(제한, host 네트워크) → `ps` → `rm` 거부 → `stop`(SIGKILL) → `rm`, 그리고 reader·operator의 거부를 확인합니다

### 대표 이미지 VM 시험 (WBS 2.14)

`test vm`의 `apps` 사례가 공식 nginx·redis·postgres 이미지로 Phase 2 완료 기준 세 가지를 확인합니다(이슈 #87). 결과 표는 [빌드·실행 가이드 13절](guide.md#13-phase-2-완료-기준-점검표)에 있습니다.

- **시험 이미지:** `xtask/src/test_images.rs`에 인덱스 다이제스트로 고정합니다(`nginx:1.30-alpine`, `redis:8-alpine`, `postgres:18-alpine`, 압축 약 190MB).
  - 처음 한 번만 러너가 Docker Hub에서 nok-image 클라이언트로 linux/amd64를 받아 `$NOK_CACHE_DIR/test-images`(nok-image 저장소 배치)에 둡니다.
  - 쓸 때마다 모든 blob을 다시 해시합니다. 없거나 다르면 그 blob만 다시 받고, 그래도 다르면 시험이 실패합니다.
  - 받는 곳·캐시·보안은 [러너 보안 4.1](ci-runner-security.md#41-시험-이미지-wbs-214-87)에 있습니다.
- **레지스트리:** `test_registry`가 `nokos/check`(2.13)와 함께 이 이미지들을 Docker Hub 경로(`library/nginx` 등) 그대로, 캐시 파일에서 흘려 보냅니다. 연결마다 스레드를 씁니다.
- **VM:** 메모리 2GB, `/var`는 메모리입니다. 이미지는 `test.local/library/…@sha256:…`로 받습니다. 미러가 실패해도 Docker Hub로 넘어가지 않게 밖에 없는 이름을 씁니다.
- **응답 확인:** exec가 없으므로 같은 이미지의 클라이언트를 `--network host` 컨테이너로 띄우고 로그를 봅니다. 서버가 준비될 때까지 2초마다 다시 시도합니다(최대 3분).

| 단계 | 확인 |
|---|---|
| 서버 | nginx, redis, postgres(`POSTGRES_HOST_AUTH_METHOD=trust`)를 host 네트워크로 실행 |
| 응답 | `wget -S` → `HTTP/1.1 200 OK`, `redis-cli` PING/SET/GET, `psql -tAc 'SELECT 1'` → `1` |
| 메모리 제한 | `--memory 32m`에서 셸이 메모리를 늘림 → `exited (signal 9, out of memory)`, 안에서 본 `memory.max` = 33554432 |
| CPU 제한 | `--cpus 0.2`에서 3초 바쁜 루프 → `cpu.max` = `20000 100000`, `nr_throttled` > 0 |
| nokd 강제 종료 | `counter`(3000줄)를 띄우고 `kill-nokd` 컨테이너를 실행하면, `supervised` 예제의 도우미가 첫 nokd에 SIGKILL을 보냄(`/run/nok/containers/kill-nokd`를 기다림, 한 번만). nok-init이 다시 띄움 |
| 재시작 뒤 | 세 서버의 PID 그대로, 다시 응답, redis 값 유지, `counter` 3000줄이 차례로 모두 |
| 정리 | stop·rm 뒤 `ps`가 빔 |

- **이미지 바꾸기:** `test_images.rs`의 태그와 인덱스 다이제스트를 고칩니다. 다이제스트는 `docker buildx imagetools inspect <이미지>:<태그>`의 `Digest`(인덱스)입니다. 다음 서버 실행이 한 번 받습니다. 노트북에서는 이미지를 받지 않습니다.
- **시간:** `apps` 부팅은 약 40초입니다(첫 실행 KVM 49779945727에서 37초). 이미지를 처음 받는 시간은 따로 듭니다.

### CRI 전체 호환성 시험 (WBS 3.14)

#94 결정 7에 따라 클러스터 없이 시험 VM 한 대에서 업스트림 cri-tools v1.37.0의 Linux 검증 시험을 실행합니다. KVM이 필요한 작업이므로 승인된 브랜치에서 수동 워크플로를 실행합니다.

```sh
gh workflow run kvm.yml --ref <branch> -f critest=true -f cluster=true
gh run watch <run-id>
```

`cluster=true`는 기존 클러스터 합류 및 smoke 시험도 순차 실행하며 선택 사항입니다. 러너에서는 커널, e2fsprogs, CNI 플러그인 및 정적 OS 바이너리를 준비한 뒤 `cargo xtask test critest`를 실행합니다. 3 GiB 메모리, 2 vCPU, 4 GiB STATE 디스크의 새 VM에서 실제 nok-init과 nokd를 부팅합니다. `nok.test=critest` 시험 서비스가 `/run/nok/cri.sock`으로 연결해 Ginkgo 프로세스 두 개로 전체 검증을 수행합니다. 시험 드라이브와 initramfs의 도구만 사용하며 운영 rootfs에 쉘이나 SSH를 추가하지 않습니다. 이미지·도구의 해시 및 캐시 경로는 [러너 보안 4.5절](ci-runner-security.md#45-cri-전체-호환성-시험-wbs-314-132)을 참고합니다.

`critest=true`는 이 게스트에서만 NRI와 AppArmor를 켭니다. NRI는 NOKCONFIG가 허용한 `critest-00`, `critest-10`을 게스트 Unix 소켓에서 받습니다. cri-tools v1.37.0 고정 소스로 시험 바이너리를 빌드할 때 실제 vendored Stub이 등록하는 이름만 인덱스별 고정 이름으로 바꿉니다. 원본 릴리스로 얻은 142개 등록 목록 및 137개 기본 선택을 시험 빌드의 이름·라벨·소스 위치·선택 상태와 대조합니다. 시험 바이너리의 Go 빌드 정보에 NRI 모듈 `v0.12.2`가 있는지 확인합니다. AppArmor는 별도 VM 사례에서 쓰는 고정 parser와 정책 번들을 재사용합니다. nokd가 정책을 적재한 뒤 enforcing 상태와 parser의 정상 정책 수락 및 변조 입력 거절을 확인합니다. 두 Ginkgo worker의 프로필 교체는 기존 시험 진입점이 직렬화합니다.

전체 critest 게스트의 부팅 번들은 `nok-critest-runtime-default`를 enforcing 기본 프로필로 씁니다. 일반 workload의 파일 접근과 네트워크 및 capability 판정을 기존 런타임 제한에 맡겨 기본 시험의 교란을 줄입니다. 고정 upstream의 named 정책 두 개는 원본 346바이트(SHA-256 `82d048a73e029acfd07dc1706d58f4bd4b64569af0833eef76c4bec44022b6b4`) 그대로 유지하며, 시험 `sudo`는 이 원본만 검증하고 교체합니다. 전체 suite의 준비 검사는 기본 프로필과 두 named 프로필의 enforcing 상태를 확인합니다.

GitHub 기본 러너에서는 `cargo xtask test critest --inventory-only`로 VM 없이 같은 빌드 정보와 두 목록을 검사합니다. 원본은 일반 CI의 `critest-inventory` artifact에 남습니다.

실행마다 다음 파일을 `target/xtask/test-critest/`에 남기며, Actions의 `critest-results` artifact에서 받을 수 있습니다.

| 파일 | 내용 |
|---|---|
| `console.log` | 커널, nok-init, nokd 및 critest의 직렬 콘솔 원문 |
| `release-inventory.json` | 공식 릴리스 바이너리의 dry-run 목록과 기본 선택 |
| `inventory.json` | 게스트에 넣은 바이너리의 dry-run 목록과 기본 선택 |
| `nri-build-info.txt` | 게스트 critest의 `go version -m` 출력과 NRI 모듈 버전 |
| `results.json` | 실제 CRI 호출의 Ginkgo 결과, 개별 실패 및 skip 사유 |
| `summary.json` | `inventory.json`과 `results.json`을 시험 이름과 소스 위치로 대조한 집계 |
| `environment-error.txt` | VM 기동·게스트 준비 또는 AppArmor 정책 적재에서 환경 실패가 있으면 사유 기록 |

G2 통과율 분모는 dry-run에서 업스트림이 기본 선택한 137개 검증입니다. 95%에는 최소 131개 성공이 필요합니다. 업스트림 자체가 기본 검증에서 제외한 벤치마크 수와 이름을 함께 표시합니다. 선택된 항목은 성공, 실패, 명시적 skip, 미실행을 모두 셉니다. 통과율은 `성공 / 검증 전체`로 계산하고 `성공 / (성공 + 실패)`도 참고 수치로 표시합니다. 실행하지 못한 항목과 skip은 G2 통과로 인정하지 않습니다. 95% 미달, 불완전한 시험, 환경 실패는 xtask가 실패를 반환합니다. 개별 원인은 콘솔과 원본 보고서를 대조해 판단합니다.

### 퍼징 (WBS 2.7, 3.13)

외부 입력을 읽는 해석기를 cargo-fuzz(libFuzzer)로 퍼징합니다(#77).

- **위치:** `fuzz/`는 워크스페이스 밖의 별도 크레이트입니다(자기 `Cargo.lock`). OS 바이너리에는 들어가지 않습니다.
- **툴체인:** `fuzz/rust-toolchain.toml`의 날짜 고정 nightly입니다. 루트 툴체인(stable)은 그대로입니다. 노트북에 nightly를 설치하지 않고 퍼징 이미지(`nokos-builder:fuzz`)에서 돌립니다.

| 대상 | 진입 함수 | 확인하는 것(충돌 말고도) |
|---|---|---|
| `reference` | `Reference::parse`, `Digest::parse` | 다시 찍은 값이 같은 값으로 읽힘 |
| `manifest` | `parse_manifest` (첫 바이트로 미디어 형식) | 레이어·인덱스·크기 한도 |
| `config` | `parse_config` | 레이어 수, 목록 항목 수·길이 한도 |
| `registry_auth` | `parse_challenge`, `parse_token`, `parse_retry_after` | realm 있음, 토큰 수명·대기 시간 범위 |
| `tar_header` | `Archive`(헤더, pax, GNU 긴 이름), `path::classify` | 경로가 레이어 안, 길이 한도 |
| `unpack` | `decode` + `apply` (첫 바이트로 압축), 입력마다 새 임시 디렉터리 | 레이어 디렉터리 밖에 아무것도 생기지 않음. 리눅스 전용 |
| `init_proto` | `decode_request`, `decode_reply` | 다시 인코딩해도 크기 한도 안, 같은 메시지 |
| `cgroup_stats` | `cgroup::parse::{value, keyed, pressure}` | 입력·줄 수 한도 |
| `machine_config` | `nok_config::schema::parse` | 호스트 이름 규칙, 시간 서버 3개 이하 |
| `cri_log` | `nok_runtime::log::entry::{parse, split}` | 나눈 항목을 다시 읽으면 원래 출력, 항목 길이 한도 |
| `cni_config` | `parse_list`, `parse_single`, `stdin` | 캐시·플러그인 이름, 지원 버전, prevResult 및 capability 전달 |
| `cni_result` | `parse_result`, `parse_error`, `pod_ips` | IP·라우트 접두사, 인터페이스 인덱스, 중복 제거·IPv4 우선, 원본 JSON 보존 |
| `cri_container` | `CreateContainerRequest::decode`, `containers::convert::convert`, `resolv_conf`, `log_path` | 고정된 이미지·샌드박스 입력에서 로그·마운트 경로, UID/GID·보조 그룹, stop signal, namespace·cgroup 및 seccomp 불변 조건. passwd/group 입력도 변환 |
| `cri_sandbox` | `RunPodSandboxRequest::decode`, `sandbox::convert::convert` | metadata, namespace·hostname·sysctl 소유, cgroup 경로, 호스트 포트 |
| `cri_resources` | `UpdateContainerResourcesRequest::decode`, `update_resources` | 지원하지 않는 요청 거부, 0(생략)·-1(무제한)·부분 갱신·unified 보존 |
| `spdy_frame` | `nok_cri::streaming::spdy::{frame, zlib}` (연결의 바이트를 프레임 단위로, 헤더 블록은 zlib 하나로) | DATA는 다시 써도 같은 프레임, 페이로드·헤더 블록·헤더 개수 한도 |

```sh
cargo xtask builder image --fuzz                                        # 퍼징 이미지
cargo xtask builder run --fuzz cargo xtask fuzz run --seconds 60        # 전체, 1분
cargo xtask builder run --fuzz cargo xtask fuzz run --seconds 30 unpack # 대상 하나
cargo xtask builder run --fuzz cargo xtask fuzz cmin                    # 말뭉치 줄이기
```

- **동시 실행:** `run`은 대상을 7칸으로 나눠 동시에 돌립니다. 이미지 파서 6개(`reference`~`unpack`)는 칸 하나씩, 나머지 10개는 한 칸에서 시간을 나눕니다(일반 CI 60초 설정에서는 각 6초). 프로세스마다 메모리 1 GiB, 입력 하나 30초, 입력 길이는 `unpack` 1 MiB, 나머지 64 KiB까지입니다.
- **CRI 범위:** 실제 gRPC 메시지와 같은 protobuf 바이트를 prost로 읽습니다. 컨테이너 대상은 첫 바이트(3으로 나눈 나머지)로 CreateContainer 요청·passwd·group 입력을 선택합니다. 순수 변환만 실행하며 파일을 만들거나 namespace·cgroup·CNI 플러그인을 실행하지 않습니다. 자원 갱신에서 현재 커널 값과 합쳐 쓰는 계획, 실제 쓰기·롤백 및 CRI RPC 상태 검사 등은 별도 단위·VM 시험 범위입니다. CI의 짧은 퍼징은 시작 말뭉치와 무충돌 여부를 확인하는 스모크 검사입니다. 필요하면 새 대상별로 시간을 지정해 더 실행합니다.
- **초기 말뭉치:** `fuzz/examples/seeds.rs`가 시험 fixture와 작은 예(tar는 세 가지 압축)를 `target/fuzz/seeds/`에 만듭니다.
- **결과:** `target/fuzz/corpus/`(쌓인 말뭉치), `target/fuzz/logs/`, `target/fuzz/summary.md`. 충돌한 입력은 `fuzz/artifacts/<대상>/`에 남습니다.
- **재현:** `cargo xtask builder run --fuzz bash`로 들어가 `cargo +nightly-2026-12-01 fuzz run --fuzz-dir fuzz <대상> fuzz/artifacts/<대상>/crash-…` (날짜는 `fuzz/rust-toolchain.toml`의 것)
- **서버:** `fuzz.yml`(6장). 완료 기준 "이미지 파서 퍼징 24시간 무충돌"은 main에서 6시간 × 4회(`-f rounds=4`, 한 번 실행)로 채우고 2.14에서 판정합니다(#52 결정 8).
- **대상 추가:** `fuzz/fuzz_targets/`에 파일, `fuzz/Cargo.toml`에 `[[bin]]`, `xtask/src/fuzz.rs`의 `LANES`에 이름, `seeds.rs`에 초기 입력. xtask 시험이 `LANES`와 `[[bin]]`이 맞는지 확인합니다.

### 커널 빌드 (WBS 1.1)

```sh
cargo xtask builder run cargo xtask kernel                  # 받기, 설정 검사, 빌드
cargo xtask builder run cargo xtask kernel --config-only    # 설정 검사까지만
cargo xtask test vm                                         # 가장 최근에 빌드한 커널로 부팅
```

`kernel/base.config`(공통)와 `kernel/profiles/virt-x86_64.config`(QEMU/KVM)를 tinyconfig에 합칩니다. 조각에 적은 값이 최종 `.config`와 다르면 실패합니다. 대부분 그 옵션이 의존하는 다른 옵션이 빠진 경우입니다. 커널은 모놀리식이라 최종 `.config`에 `=m` 항목이나 `CONFIG_MODULES=y`가 있어도 실패합니다(ADR-015). 필요한 기능은 프로필 조각에 `=y`로 더합니다. 결과물은 `target/kernel/`(빌더 안에서는 `target/builder/kernel/`)에 생깁니다.

macOS에서는 빌더로도 작업 폴더 안에서 커널을 빌드할 수 없습니다. 커널 소스에는 대소문자만 다른 파일이 있는데 macOS 파일 시스템은 이를 구분하지 않기 때문입니다. CI(`kvm.yml`)로 빌드하거나, `CARGO_TARGET_DIR`을 Docker 볼륨으로 지정합니다. x86_64가 아닌 컴퓨터에서는 크로스 컴파일러를 설치하고 `CROSS_COMPILE`도 지정합니다.

### 테스트 클러스터 (WBS 0.7, 3.10)

```sh
cargo xtask cluster up            # Ubuntu 컨트롤 플레인 3GB + NokOS 워커 1대 2GB, 모두 Ready까지 대기
cargo xtask cluster up --worker-os ubuntu   # 비교용: Ubuntu 워커
cargo xtask cluster smoke         # flannel·kube-proxy가 모든 노드에서 도는지, 서비스 DNS + Pod 간 통신, 서버 Pod가 워커에 있는지
cargo xtask cluster ssh nok-cp    # 컨트롤 플레인 접속 (NokOS 워커는 SSH 없음)
cargo xtask cluster logs          # 시리얼 콘솔과 설치 로그 (NokOS 워커는 콘솔에 nok-init·nokd·kubelet 로그)
cargo xtask cluster down          # VM 정지, 상태 삭제 (이미지 캐시는 유지)
```

| 노드 | OS | 메모리 | 클러스터 IP | 네트워크 |
|---|---|---|---|---|
| `nok-cp` | Ubuntu 26.04 + kubeadm·containerd | 3GB | 10.77.0.10 | NAT NIC(SSH·API 포워딩) + 클러스터 NIC. 클러스터망을 NAT NIC로 masquerade |
| `nok-w1` | NokOS 디스크 이미지(`cargo xtask disk`) | 2GB | 10.77.0.11 | 클러스터 NIC 하나(`eth0`), 게이트웨이 = `nok-cp`, DNS `10.0.2.3` |

- 쿠버네티스 1.37.4(rootfs kubelet과 같은 버전), CNI flannel v0.28.11(nftables), kube-proxy nftables 모드. VM끼리는 QEMU 멀티캐스트 소켓 네트워크(10.77.0.0/24)로 연결되므로 root 권한이나 브리지 설정이 필요 없습니다.
- NokOS 워커는 UEFI(OVMF)로 디스크 이미지 위 qcow2 오버레이(10G)를 부팅하고, 설정 드라이브의 `cluster:`(ADR-021)로 합류합니다. CA는 xtask가 만들어 kubeadm에 준 것이고, 부트스트랩 토큰도 xtask가 만듭니다. 컨트롤 플레인 설치가 끝난 뒤에 띄웁니다.
- 필요한 것: `cargo xtask builder run cargo xtask disk`와 `cargo xtask builder run cargo xtask ovmf`의 결과, 호스트의 `mkfs.fat`·`mcopy`.
- 템플릿은 `tests/cluster/`에 있습니다.

KVM이 없는 로컬 머신에서는 `cargo xtask cluster up --render-only`로 cloud-init·kubeadm 설정과 NokOS 머신 설정 파일만 만들어 확인할 수 있습니다.

## 6. CI

| 워크플로 | 러너 | 실행 시점 | 내용 |
|---|---|---|---|
| `ci.yml` | GitHub 기본 (`ubuntu-24.04`) | 모든 PR, `main` 푸시 | fmt, clippy, nextest, cargo-deny, musl 빌드, 퍼징 1분(`fuzz/`의 fmt·clippy·deny 포함) |
| `kvm.yml` | 자체 호스팅 `nokos-ci` (`self-hosted, linux, x64, kvm`) | 수동 실행, `main` 푸시 | x86_64 빌더 이미지, NokOS 커널 빌드와 부팅 테스트. 테스트 클러스터와 짧은 퍼징(`fuzz_minutes`)은 수동 실행에서 선택할 때만 |
| `fuzz.yml` | 자체 호스팅 `nokos-ci` | 수동 실행(회차마다 기본 360분, `rounds` 1~4회 차례로), `kvm.yml`에서 호출(1회) | 퍼징(WBS 2.7). 말뭉치는 서버 `$NOK_CACHE_DIR/fuzz/corpus`에 이어 쌓음. 충돌 입력·로그는 artifact `fuzz-results-round-<N>`. `kvm.yml`과 같은 동시 실행 그룹 |
| `boot-loop.yml` | 자체 호스팅 `nokos-ci` | 수동 실행만 | 디스크 이미지 부팅 반복 시험(WBS 1.13). `kvm.yml`과 같은 동시 실행 그룹이라 함께 돌지 않음 |

클러스터 테스트(약 20~40분)는 수동으로만 돌립니다(`cluster=true`). `kernel` 작업 끝에서 방금 만든 디스크 이미지로 NokOS 워커를 띄웁니다. 다음 작업에서 checkout하면 `target/`이 지워지기 때문입니다. 시리얼 콘솔은 artifact `cluster-consoles`로 올라갑니다. `tests/cluster/`, `xtask/src/cluster.rs`나 노드에 닿는 코드(nokd, nok-cri, nok-net, rootfs)를 고치면 직접 돌려 확인합니다.

KVM 작업은 서버에 접속하지 않고 워크플로로 실행합니다.

```sh
gh workflow run kvm.yml --ref <브랜치>                  # 클러스터 제외
gh workflow run kvm.yml --ref <브랜치> -f cluster=true  # 클러스터 포함
gh workflow run kvm.yml --ref <브랜치> -f fuzz_minutes=5  # 브랜치의 fuzz.yml을 5분
gh workflow run fuzz.yml                                # main에서 6시간 1회
gh workflow run fuzz.yml -f rounds=4                    # main에서 6시간 × 4회 = 24시간 (약 26시간)
gh run watch
```

퍼징 여러 회는 **한 번 실행에 `rounds`(1~4)로** 줍니다. 같은 동시 실행 그룹(`kvm-host`)에는 기다리는 실행이 하나만 남고 나머지는 취소되므로, `fuzz.yml`을 네 번 따로 실행하면 일부가 사라집니다. 회차는 matrix로 하나씩 차례로 돌고(`max-parallel: 1`), 한 회차가 실패하면(충돌 포함) 남은 회차는 돌지 않습니다(`fail-fast`). 각 회차는 `minutes`(최대 420)만큼 퍼징하고 시간 한도는 540분이며, 말뭉치는 서버에 남아 다음 회차가 이어 씁니다. 결과는 회차마다 artifact `fuzz-results-round-<N>`과 Summary의 `Round N`에 있습니다. `kvm.yml`이 부르는 짧은 퍼징은 1회차로 돕니다.

서버 준비는 `scripts/provision-ci-host.sh`, 러너 보안 설정은 [ci-runner-security.md](ci-runner-security.md)를 참고하세요.

## 7. 저장소 구조

```text
crates/         # nok-init, nokd, nokctl과 라이브러리 크레이트
xtask/          # 빌드·이미지·VM·클러스터 자동화
builder/        # 빌더 컨테이너 정의 (퍼징 이미지 단계 포함)
fuzz/           # 퍼징 대상 (워크스페이스 밖, nightly)
tests/cluster/  # 테스트 클러스터 템플릿 (cloud-init, kubeadm, 스모크 테스트)
scripts/        # 서버 준비 스크립트 (사람이 직접 실행)
docs/           # 계획서, ADR, 가이드
```

전체 목표 구조는 [계획서 7장](plan.md#저장소-구조)을 참고하세요.

## 8. 규칙

- 설계 결정은 [ADR](adr/)로 남깁니다.
- 커밋 메시지는 [Conventional Commits](https://www.conventionalcommits.org/) 형식입니다. 예: `feat(nok-init): mount cgroup2`
- 로그 수준은 `NOK_LOG` 환경 변수로 조정합니다(`RUST_LOG`와 같은 문법). 예: `NOK_LOG=debug`

### NRI 수명주기 연동 시험

NRI는 기본 비활성입니다. 머신 설정의 `nri.plugins`에 허용할 이름과 두 자리 문자열 인덱스를 명시하면 nokd가 `/run/nok/nri/nri.sock`을 엽니다. 예시의 `gate`가 등록·동기화를 끝낼 때까지 새 Pod와 컨테이너 생성은 실패합니다.

```yaml
version: 1
nri:
  plugins:
    - {name: gate, index: "00", required: true}
    - {name: audit, index: "10"}
```

소켓은 root 소유 0700 디렉터리 안에 0600으로 생성합니다. 승인된 root 플러그인이 직접 연결하며 재시작 후에는 새로 등록하고 동기화합니다. NRI 디렉터리나 상위 경로를 바인드하는 CRI 마운트는 거부합니다. 복구된 컨테이너에 해당 마운트가 있으면 NRI 리스너를 열지 않습니다. 리소스 변경 응답과 `UpdateContainers`는 거부합니다. [ADR-024](adr/024-NRI-수명주기-연동.md)

`cargo xtask test nri`는 KVM 워크플로 수동 실행에서 고정 cri-tools v1.37.0 소스의 Go Stub을 사용합니다. 2 vCPU·2 GiB 시험 VM은 네트워크 장치 없이 부팅하며 시험 이미지는 게스트 루프백에서만 제공합니다. 소켓은 게스트 안에서 접근합니다. 일반 부팅과 클러스터 smoke는 같은 커밋에서 별도로 실행합니다.
