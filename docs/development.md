# 개발 가이드

새 개발자가 이 문서만 보고 빌드와 테스트를 돌릴 수 있게 하는 것이 목표입니다 (Phase 0 완료 기준).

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

`/dev/kvm`이 있으면 KVM 가속, 없으면 TCG(소프트웨어 에뮬레이션)로 실행합니다. `--kernel` 없이 `--disk`만 주면 `cargo xtask ovmf`로 복사한 펌웨어가 디스크를 부팅합니다. 디스크 이미지를 만드는 방법은 아래 "디스크 이미지 (WBS 1.9)"를 참고하세요. 디스크에 쓰므로 이미지를 지키려면 qcow2 overlay(`qemu-img create -f qcow2 -F raw -b nokos.img node.qcow2`)를 씁니다.

## 5. xtask 명령 현황

| 명령 | 상태 | KVM 필요 |
|---|---|---|
| `cargo xtask build` | 동작 | - |
| `cargo xtask vm` | 동작 (커널 직접 지정, 또는 디스크 이미지를 UEFI로 부팅) | 권장 (없으면 TCG) |
| `cargo xtask test vm` | 동작: NokOS 커널로 nok-init을 PID 1로 부팅해 마운트, 로그, 서비스 재시작, 좀비 회수, 재부팅, 전원 차단, 진짜 nokd의 시작과 정상 종료, DHCP와 정적 IP, 시간 동기화, 설정 드라이브, STATE 파티션, VM 밖에서 nokctl로 접속과 재부팅 확인, 부팅 타임라인, 디스크 이미지를 UEFI로 부팅, 설정 드라이브의 관리 API 인증서(열여덟 번 부팅). 커널, e2fsprogs, 디스크 이미지, OVMF를 먼저 준비해야 함 | 권장 (없으면 TCG) |
| `cargo xtask test boot-loop` | 동작: 디스크 이미지를 UEFI로 100번 부팅하고(매번 전원 차단), 디스크를 키운 뒤 5번 더 부팅. STATE 유지 확인, 부팅 단계별 통계(WBS 1.13). e2fsprogs, 디스크 이미지, OVMF를 먼저 준비해야 함 | 필요 (서버에서만) |
| `cargo xtask kernel` | 동작 (WBS 1.1): 고정 버전 커널을 `kernel/` 설정 조각으로 빌드. 리눅스 전용 | - |
| `cargo xtask rootfs` | 동작 (WBS 1.9): 읽기 전용 루트 파일시스템(erofs)을 `target/image/x86_64`에 만듦. 빌더 안에서 실행 | - |
| `cargo xtask disk` | 동작 (WBS 1.9): GPT 디스크 이미지와 GPL 소스(`sources/`), `SHA256SUMS`. `--qcow2`는 qcow2 사본, `--check`는 두 번 만들어 바이트 비교. 빌더 안에서 실행 | - |
| `cargo xtask ovmf` | 동작 (WBS 1.9): 빌더 이미지의 고정 OVMF를 `target/ovmf`로 복사(시험 전용). 빌더 안에서 실행 | - |
| `cargo xtask e2fsprogs` | 동작 (WBS 1.8): 빌더 이미지의 mke2fs, e2fsck, resize2fs를 `target/e2fsprogs`로 복사. 빌더 안에서 실행 | - |
| `cargo xtask proto` | 동작: 관리 API의 Rust 코드를 proto 파일에서 생성. `--check`는 비교만 함. `protoc`가 있는 빌더에서 실행 | - |
| `cargo xtask builder image / run` | 동작 | - |
| `cargo xtask cluster up / status / smoke / logs / ssh / down` | 동작 (WBS 0.7) | **필수** |
| `rootfs`, `uki`, `disk`, `bench` | Phase 1 이후 | |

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

디스크 이미지로 켠 노드는 설정 드라이브의 `pki/` 폴더에서 관리 API 인증서를 받습니다. 인증서와 키는 운영자가 만듭니다.

| 드라이브의 파일 | 내용 | 노드에 두는 곳 |
|---|---|---|
| `pki/ca.crt` | **클라이언트 인증서**를 서명한 CA | `/var/lib/nok/pki/ca.crt` (0644) |
| `pki/node.crt` | 노드 인증서. SAN에 nokctl `--node`로 쓸 이름이나 주소 | `/var/lib/nok/pki/node.crt` (0644) |
| `pki/node.key` | 노드 개인 키 | `/var/lib/nok/pki/node.key` (0600) |

OpenSSL 3으로 만드는 예입니다. CA 하나로 노드 인증서와 클라이언트 인증서를 모두 서명합니다. macOS의 `openssl`(LibreSSL)이 만든 EC 키는 약 256개에 하나꼴로 노드가 읽지 못하므로 OpenSSL 3을 권합니다.

```sh
# CA
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -days 3650 \
  -subj "/CN=nokos ca" -addext basicConstraints=critical,CA:TRUE -keyout ca.key -out ca.crt
# 노드 인증서
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc \
  -subj "/CN=node-1" -keyout node.key -out node.csr
printf 'basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:node-1,IP:10.0.0.5\n' > node.ext
openssl x509 -req -in node.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 365 -sha256 \
  -extfile node.ext -out node.crt
# 클라이언트 인증서: 이름과 권한(reader, operator, admin)
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc \
  -subj "/CN=alice" -keyout client.key -out client.csr
printf 'basicConstraints=CA:FALSE\nextendedKeyUsage=clientAuth\nsubjectAltName=URI:urn:nokos:user:alice,URI:urn:nokos:role:admin\n' > client.ext
openssl x509 -req -in client.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 365 -sha256 \
  -extfile client.ext -out client.crt
chmod 600 client.key

# 설정 드라이브
mkfs.fat -C -n NOKCONFIG drive.img 1024
mcopy -i drive.img config.yaml ::config.yaml
mmd -i drive.img ::pki
mcopy -i drive.img ca.crt node.crt node.key ::pki/

# nokctl: ~/.config/nokos에 ca.crt(노드 인증서를 서명한 CA), client.crt, client.key
mkdir -p ~/.config/nokos
cp ca.crt client.crt client.key ~/.config/nokos/
nokctl --node 10.0.0.5 version
```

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

```sh
nokctl version                                   # nokctl 버전
nokctl --node node1 version                      # 노드의 nokd 버전도 표시
nokctl --node node1 logs nokd --tail 50          # 지난 로그 (kernel, nok-init, nokd)
nokctl --node node1 logs kernel --follow         # 새 로그를 계속 보기
nokctl --node node1 reboot                       # 노드 이름을 입력해야 실행
nokctl --node node1 poweroff --yes               # 묻지 않고 실행 (자동화용)
nokctl --node node1 boot-timeline                # 부팅 단계별 시각 (아래 참고)
```

노드 주소는 `이름`, `이름:포트`, `IPv6`, `[IPv6]:포트`로 적습니다. 기본 포트는 50443입니다. 노드 인증서에 이 이름이나 주소가 들어 있어야 합니다. 항상 mTLS로 접속하며, 인증서 검증을 끄는 방법은 없습니다.

| 파일 | 기본 경로 | 옵션 |
|---|---|---|
| 노드 인증서를 서명한 CA | `~/.config/nokos/ca.crt` | `--ca` |
| 내 인증서 | `~/.config/nokos/client.crt` | `--cert` |
| 내 개인 키 (권한 0600) | `~/.config/nokos/client.key` | `--key` |

| 종료 코드 | 뜻 |
|---|---|
| 0 | 성공 |
| 1 | 노드가 오류를 돌려줌, 또는 출력 실패 |
| 2 | 잘못된 사용법, 확인하지 않음, 인증서 파일 문제 |
| 3 | 접속 실패. 인증서가 맞지 않는 경우도 포함 |
| 4 | 권한 부족, 또는 인증서에 이름이나 권한이 없음 |
| 5 | 제한 시간 초과 |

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

### 커널 빌드 (WBS 1.1)

```sh
cargo xtask builder run cargo xtask kernel                  # 받기, 설정 검사, 빌드
cargo xtask builder run cargo xtask kernel --config-only    # 설정 검사까지만
cargo xtask test vm                                         # 가장 최근에 빌드한 커널로 부팅
```

`kernel/base.config`(공통)와 `kernel/profiles/virt-x86_64.config`(QEMU/KVM)를 tinyconfig에 합칩니다. 조각에 적은 값이 최종 `.config`와 다르면 실패합니다. 대부분 그 옵션이 의존하는 다른 옵션이 빠진 경우입니다. 커널은 모놀리식이라 최종 `.config`에 `=m` 항목이나 `CONFIG_MODULES=y`가 있어도 실패합니다(ADR-015). 필요한 기능은 프로필 조각에 `=y`로 더합니다. 결과물은 `target/kernel/`(빌더 안에서는 `target/builder/kernel/`)에 생깁니다.

macOS에서는 빌더로도 작업 폴더 안에서 커널을 빌드할 수 없습니다. 커널 소스에는 대소문자만 다른 파일이 있는데 macOS 파일 시스템은 이를 구분하지 않기 때문입니다. CI(`kvm.yml`)로 빌드하거나, `CARGO_TARGET_DIR`을 Docker 볼륨으로 지정합니다. x86_64가 아닌 컴퓨터에서는 크로스 컴파일러를 설치하고 `CROSS_COMPILE`도 지정합니다.

### 테스트 클러스터 (WBS 0.7)

```sh
cargo xtask cluster up            # 컨트롤 플레인 3GB + 워커 1대 2GB, 모두 Ready까지 대기 (약 15~25분)
cargo xtask cluster smoke         # 서비스 DNS + Pod 간 통신 확인
cargo xtask cluster ssh nok-cp    # 노드 접속
cargo xtask cluster down          # VM 정지, 상태 삭제 (이미지 캐시는 유지)
```

Ubuntu 26.04 클라우드 이미지에 kubeadm 1.37과 Cilium을 올립니다. VM끼리는 QEMU 멀티캐스트 소켓 네트워크(10.77.0.0/24)로 연결되므로 root 권한이나 브리지 설정이 필요 없습니다. 지금 워커는 비교 기준용 Ubuntu 노드이고, NokOS 워커는 Phase 3에서 추가합니다. 템플릿은 `tests/cluster/`에 있습니다.

KVM이 없는 로컬 머신에서는 `cargo xtask cluster up --render-only`로 cloud-init·kubeadm 설정 파일만 만들어 확인할 수 있습니다.

## 6. CI

| 워크플로 | 러너 | 실행 시점 | 내용 |
|---|---|---|---|
| `ci.yml` | GitHub 기본 (`ubuntu-24.04`) | 모든 PR, `main` 푸시 | fmt, clippy, nextest, cargo-deny, musl 빌드 |
| `kvm.yml` | 자체 호스팅 `nokos-ci` (`self-hosted, linux, x64, kvm`) | 수동 실행, `main` 푸시 | x86_64 빌더 이미지, NokOS 커널 빌드와 부팅 테스트. 테스트 클러스터는 수동 실행에서 선택할 때만 |
| `boot-loop.yml` | 자체 호스팅 `nokos-ci` | 수동 실행만 | 디스크 이미지 부팅 반복 시험(WBS 1.13). `kvm.yml`과 같은 동시 실행 그룹이라 함께 돌지 않음 |

클러스터 테스트(약 10분)는 수동으로만 돌립니다. 지금은 Ubuntu 노드만 쓰므로 NokOS를 시험하지 않기 때문입니다. `tests/cluster/`나 `xtask/src/cluster.rs`를 고치면 직접 돌려 확인합니다. Phase 3에서 NokOS 워커를 추가할 때 자동 실행을 다시 정합니다.

KVM 작업은 서버에 접속하지 않고 워크플로로 실행합니다.

```sh
gh workflow run kvm.yml --ref <브랜치>                  # 클러스터 제외
gh workflow run kvm.yml --ref <브랜치> -f cluster=true  # 클러스터 포함
gh run watch
```

서버 준비는 `scripts/provision-ci-host.sh`, 러너 보안 설정은 [ci-runner-security.md](ci-runner-security.md)를 참고하세요.

## 7. 저장소 구조

```text
crates/         # nok-init, nokd, nokctl과 라이브러리 크레이트
xtask/          # 빌드·이미지·VM·클러스터 자동화
builder/        # 빌더 컨테이너 정의
tests/cluster/  # 테스트 클러스터 템플릿 (cloud-init, kubeadm, 스모크 테스트)
scripts/        # 서버 준비 스크립트 (사람이 직접 실행)
docs/           # 계획서, ADR, 가이드
```

전체 목표 구조는 [계획서 7장](plan.md#저장소-구조)을 참고하세요.

## 8. 규칙

- 설계 결정은 [ADR](adr/)로 남깁니다.
- 커밋 메시지는 [Conventional Commits](https://www.conventionalcommits.org/) 형식입니다. 예: `feat(nok-init): mount cgroup2`
- 로그 수준은 `NOK_LOG` 환경 변수로 조정합니다(`RUST_LOG`와 같은 문법). 예: `NOK_LOG=debug`
