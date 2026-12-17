# 빌드·실행 가이드 (Phase 2)

NokOS 디스크 이미지를 만들고, VM으로 켜고, nokctl로 다루고, 컨테이너를 실행하는 방법입니다. 코드를 고치려는 사람은 [개발 가이드](development.md)를 함께 보세요.

각 절 끝의 **시험**은 그 절의 내용을 서버 CI에서 확인하는 시험 이름입니다. 시험이 바뀌면 이 문서도 함께 고칩니다.

## 1. 무엇을 만드나

디스크 이미지 한 장(`nokos.img`)입니다. UEFI 펌웨어가 이 이미지를 부팅하면 다음이 일어납니다.

1. 커널이 읽기 전용 루트(erofs)를 마운트하고 `nok-init`을 PID 1로 실행합니다.
2. `nok-init`이 STATE 파티션을 준비해 `/var`에 마운트합니다. 첫 부팅이면 포맷합니다.
3. `nokd`가 설정 드라이브를 읽고, 네트워크(DHCP 또는 정적 IP)와 시간을 맞추고, 관리 API(mTLS, 포트 50443)를 엽니다.
4. 밖에서 `nokctl`로 버전, 로그, 부팅 타임라인을 보고 재부팅·전원 끄기를 합니다.

| 있는 것 | 아직 없는 것 |
|---|---|
| UEFI 부팅, 읽기 전용 루트, STATE 파티션(`/var`) 자동 포맷·확장 | 쿠버네티스(kubelet, 컨테이너 런타임): Phase 2·3 |
| DHCP·정적 IP, DNS, SNTP 시간 동기화 | Secure Boot, dm-verity, A/B 업데이트: Phase 4 |
| 설정 드라이브(`config.yaml`, 관리 API 인증서) | 쉘, SSH. 앞으로도 넣지 않습니다(ADR-011) |
| 관리 API와 nokctl, 부팅 타임라인 | virtio 말고 다른 장치 드라이버. 그래서 **실제 장비에서는 부팅되지 않습니다** |

## 2. 준비물

| 할 일 | Linux x86_64 (KVM) | macOS |
|---|---|---|
| Rust 빌드·시험, musl 정적 빌드 | 됨 | 됨 |
| 커널 빌드 | 빌더 컨테이너에서 됨 | 작업 폴더에서는 안 됨. 커널 소스에 대소문자만 다른 파일이 있기 때문입니다([개발 가이드](development.md#커널-빌드-wbs-11)) |
| rootfs, 디스크 이미지 | 빌더 컨테이너에서 됨 | 커널이 없으면 안 됨 |
| VM 실행 | KVM으로 빠름 | x86 에뮬레이션(TCG)뿐이라 매우 느림. 권하지 않음 |
| 인증서 만들기, nokctl | 됨 | 됨. OpenSSL 3 권장(아래 5절) |

**디스크 이미지는 Linux x86_64 컴퓨터에서 만들고 실행하는 것을 기준으로 합니다.** Mac에서는 nokctl과 인증서만 만들고, 노드는 Linux 컴퓨터나 하이퍼바이저에서 켜는 방법을 권합니다.

Linux 컴퓨터에 필요한 것:

| 도구 | 쓰는 곳 |
|---|---|
| rustup, Docker | 빌드 (툴체인과 이미지 도구는 빌더 컨테이너에 고정) |
| `qemu-system-x86`, `qemu-utils` | VM 실행, qcow2 overlay (빌더 밖, 이 컴퓨터에서 실행) |
| `dosfstools`, `mtools` | 설정 드라이브 만들기 (`mkfs.fat`, `mcopy`, `mmd`) |
| OpenSSL 3 | 인증서 만들기 |
| `/dev/kvm` 권한 | 사용자를 `kvm` 그룹에 넣기 |

```sh
git clone https://github.com/NokOS-dev/NokOS.git && cd NokOS
rustup toolchain install
```

## 3. 빌드

```sh
cargo xtask builder image                          # 빌더 컨테이너 이미지 (처음 한 번은 오래 걸림)
cargo xtask builder run cargo xtask kernel         # 커널
cargo xtask builder run cargo xtask e2fsprogs      # mke2fs, e2fsck, resize2fs
cargo xtask builder run cargo xtask rootfs         # 읽기 전용 루트 (erofs)
cargo xtask builder run cargo xtask disk --check   # 디스크 이미지. --check는 두 번 만들어 비교
cargo xtask builder run cargo xtask ovmf           # 시험용 UEFI 펌웨어
```

산출물은 `target/image/x86_64/`에 생깁니다.

| 파일 | 내용 |
|---|---|
| `nokos.img` | 디스크 이미지 (raw GPT). `disk --qcow2`를 주면 `nokos.qcow2`도 |
| `rootfs.erofs`, `esp.img` | 이미지에 들어간 루트와 ESP |
| `rootfs.manifest` | 루트의 파일 목록과 sha256 |
| `SHA256SUMS` | 위 파일들과 `sources/`의 sha256 |
| `sources/` | 이미지에 들어간 GPL 프로그램(커널, e2fsprogs)의 소스와 커널 설정 조각 |

- **확인:** `cd target/image/x86_64 && sha256sum -c SHA256SUMS`
- **같은 입력, 같은 이미지:** 시각, UUID, GUID를 고정하므로 같은 커밋이면 같은 바이트가 나옵니다. `--check`가 이를 확인합니다.
- **이미지를 남에게 줄 때:** `sources/`도 함께 줘야 합니다(GPL, ADR-015).
- 디스크 배치(ESP, ROOT-A/B, VERITY-A/B, STATE)는 [개발 가이드](development.md#디스크-이미지-wbs-19)에 있습니다.

**시험:** `kvm.yml`이 같은 순서로 빌드하고, 로그에 `reproducible: nokos.img <sha256>`을 남깁니다.

## 4. 설정 드라이브

설정 드라이브는 라벨이 `NOKCONFIG`인 작은 FAT 디스크입니다. 노드에 두 번째 디스크로 붙입니다. 없으면 기본값(DHCP, 시간 서버 `time.cloudflare.com`)으로 켜지지만, **인증서가 없으면 관리 API가 열리지 않습니다.**

```text
drive.img (FAT, 라벨 NOKCONFIG)
├── config.yaml
└── pki/
    ├── ca.crt      클라이언트 인증서를 서명한 CA
    ├── node.crt    노드 인증서
    └── node.key    노드 개인 키
```

`config.yaml`의 모든 항목은 선택입니다.

```yaml
version: 1
hostname: node-1
network:
  interface: eth0                # 없으면 첫 번째 네트워크 카드
  ipv4: dhcp                     # 또는 정적 IP:
  # ipv4: { address: 10.0.0.5/24, gateway: 10.0.0.1, dns: [10.0.0.2] }
time:
  servers: [time.example.com]    # 세 개까지
registries:                      # 이미지 받기 (WBS 2.13)
  mirrors:                       # 레지스트리별로 먼저 시도할 곳, 적힌 순서대로
    docker.io: ["https://mirror.example.com"]
  insecure: ["10.0.0.9:5000"]    # 평문 HTTP를 허용할 호스트 (http:// 미러는 여기 있어야 함)
  auth:                          # 호스트나 레지스트리 이름별 로그인
    ghcr.io: { username: bot, password: "..." }
```

```sh
mkfs.fat -C -n NOKCONFIG drive.img 1024
mcopy -i drive.img config.yaml ::config.yaml
mmd -i drive.img ::pki
mcopy -i drive.img ca.crt node.crt node.key ::pki/
```

| 경우 | 노드의 동작 |
|---|---|
| 설정이 잘못됨 (알 수 없는 필드, 틀린 값) | 하나도 쓰지 않음. 마지막으로 성공한 설정이나 기본값을 씀 |
| `pki/` 세 파일이 모두 있고 올바름 | `/var/lib/nok/pki`에 복사하고 관리 API를 엶 |
| `pki/`가 일부만 있거나 키와 인증서의 짝이 틀림 | 아무것도 바꾸지 않음. 있던 인증서를 씀 |
| 드라이브를 뗌 | 지난번에 받은 설정과 인증서를 씀(STATE에 저장됨) |
| 인증서 교체 | 드라이브의 파일을 바꾸고 재부팅 |

- 설정과 인증서는 부팅 때 한 번만 읽습니다.
- 드라이브 이미지를 볼 수 있는 사람(예: 하이퍼바이저 관리자)은 키도 볼 수 있습니다. 첫 부팅 뒤 떼어도 됩니다.
- 자세한 규칙: [개발 가이드](development.md#머신-설정-wbs-15)

**시험:** `test vm`의 `config`, `config-bad`, `disk-pki`, `disk-pki-kept`

## 5. 인증서 만들기

관리 API는 항상 mTLS입니다. 노드와 nokctl 모두 인증서가 필요합니다. 아래는 CA 하나로 노드 인증서와 클라이언트 인증서를 모두 서명하는 예입니다.

| 인증서 | 꼭 들어갈 것 |
|---|---|
| 노드 (`node.crt`) | `extendedKeyUsage=serverAuth`. SAN에 nokctl `--node`로 쓸 이름이나 IP |
| 클라이언트 (`client.crt`) | `extendedKeyUsage=clientAuth`. SAN에 `URI:urn:nokos:user:<이름>` 하나와 `URI:urn:nokos:role:<권한>` 하나 |

| 권한 | 할 수 있는 것 |
|---|---|
| `reader` | `version`, `logs`, `boot-timeline` |
| `operator` | 위에 더해 `reboot`, `poweroff` |
| `admin` | 위와 같음 (Phase 1) |

OpenSSL 3으로 만듭니다. macOS 기본 `openssl`(LibreSSL)이 만든 EC 키는 약 256개에 하나꼴로 노드와 nokctl이 읽지 못합니다(#33).

```sh
# CA
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -days 3650 \
  -subj "/CN=nokos ca" -addext basicConstraints=critical,CA:TRUE -keyout ca.key -out ca.crt

# 노드 인증서: 이 VM에 127.0.0.1로 접속하므로 IP:127.0.0.1을 넣음
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc \
  -subj "/CN=node-1" -keyout node.key -out node.csr
printf 'basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:node-1,IP:127.0.0.1\n' > node.ext
openssl x509 -req -in node.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 365 -sha256 \
  -extfile node.ext -out node.crt

# 클라이언트 인증서
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc \
  -subj "/CN=alice" -keyout client.key -out client.csr
printf 'basicConstraints=CA:FALSE\nextendedKeyUsage=clientAuth\nsubjectAltName=URI:urn:nokos:user:alice,URI:urn:nokos:role:operator\n' > client.ext
openssl x509 -req -in client.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 365 -sha256 \
  -extfile client.ext -out client.crt

# nokctl이 읽는 곳
mkdir -p ~/.config/nokos
cp ca.crt client.crt client.key ~/.config/nokos/
chmod 600 ~/.config/nokos/client.key
```

- `ca.key`는 노드에 넣지 않습니다. 안전한 곳에 따로 둡니다.
- nokctl의 `ca.crt`는 **노드 인증서를 서명한 CA**이고, 노드의 `pki/ca.crt`는 **클라이언트 인증서를 서명한 CA**입니다. 위처럼 CA가 하나면 같은 파일입니다.

**시험:** `test vm`은 같은 형식의 인증서를 만들어 씁니다(`crates/nokd/src/test_pki.rs`).

## 6. QEMU로 실행 (Linux, KVM)

```sh
# 이미지를 그대로 두려고 qcow2 overlay를 만듦 (노드가 쓰는 내용은 overlay에만 남음)
qemu-img create -f qcow2 -F raw -b "$PWD/target/image/x86_64/nokos.img" node.qcow2

cargo xtask vm --disk node.qcow2 --config-drive drive.img --api-port 50443
```

| 옵션 | 뜻 |
|---|---|
| `--disk` | 부팅할 디스크. `--kernel`이 없으면 UEFI 펌웨어(`cargo xtask ovmf`)가 부팅 |
| `--config-drive` | 설정 드라이브를 두 번째 디스크로 |
| `--api-port 50443` | VM의 관리 API를 이 컴퓨터의 `127.0.0.1:50443`에만 엶 |
| `--memory-mb` | 메모리 (기본 2048) |
| `--dry-run` | QEMU 명령만 출력 |

콘솔(시리얼)에 다음이 차례로 보이면 정상입니다.

| 메시지 | 뜻 |
|---|---|
| `version 0.0.0, started as pid 1`, `root is erofs (ro)` | nok-init 시작, 루트 마운트 |
| `formatting /dev/vda6` (첫 부팅만), `/var is on the STATE partition` | STATE 준비 |
| `nokd started`, `management API certificates installed` | 설정 드라이브 읽음 |
| `management API listening` | 관리 API 열림 |
| `network configured`, `time synchronized` | 네트워크와 시간 |

다른 터미널에서:

```sh
nokctl --node 127.0.0.1 version
```

- 끄려면 `nokctl --node 127.0.0.1 poweroff`. 재부팅해도 QEMU는 끝납니다(`-no-reboot`). 같은 명령으로 다시 켜면 STATE가 이어집니다.
- 노드 디스크를 키우려면 `qemu-img resize node.qcow2 +10G`. 다음 부팅에서 STATE를 늘리느라 한 번 재부팅하므로 QEMU가 끝납니다. 다시 켜면 늘어난 크기로 씁니다.
- 펌웨어 변수 파일은 켤 때마다 새로 복사합니다(`target/xtask/vm-vars.fd`).
- 정적 IP를 설정하면 `--api-port`가 닿지 않습니다. QEMU가 주는 DHCP 주소(10.0.2.15)로만 이어 주기 때문입니다.

**시험:** `test vm`의 `disk-boot`, `disk-again`, `disk-grow`, `disk-pki`(같은 디스크 이미지, 설정 드라이브, 127.0.0.1 포트로 nokctl 접속)

## 7. 다른 VM에 쓰기

다른 하이퍼바이저에서 켤 때 맞춰야 할 것입니다. **CI가 시험하지 않는 예**이므로 하이퍼바이저마다 메뉴 이름은 다를 수 있습니다.

| 항목 | 값 | 이유 |
|---|---|---|
| 펌웨어 | UEFI (OVMF), **Secure Boot 끔** | 이미지는 아직 서명하지 않음 (Phase 4) |
| 디스크 버스 | **VirtIO Block** (`virtio-blk`) | 커널에 virtio-blk만 있음. SATA·SCSI·NVMe로 붙이면 루트를 못 찾음 |
| 네트워크 | VirtIO (`virtio-net`) | |
| 콘솔 | 시리얼 포트 | 화면 드라이버가 없어 펌웨어 로고 뒤로는 화면에 아무것도 안 나옴 |
| 두 번째 디스크 | 설정 드라이브 (raw, VirtIO Block) | |
| 메모리 | 512MiB 이상 | |

libvirt 예:

```sh
virt-install --name node-1 --memory 2048 --vcpus 2 --osinfo linux2022 \
  --boot uefi,firmware.feature0.name=secure-boot,firmware.feature0.enabled=no \
  --disk path=/var/lib/libvirt/images/node-1.qcow2,bus=virtio \
  --disk path=/var/lib/libvirt/images/node-1-drive.img,format=raw,bus=virtio \
  --network network=default,model=virtio --graphics none --import
```

Proxmox에서는 `qm importdisk <vmid> nokos.img <storage>`로 디스크를 가져오고, BIOS를 OVMF로, 디스크를 VirtIO Block으로, Secure Boot 키 등록을 끈 EFI 디스크로 설정합니다.

### 디스크 장치에 직접 쓰기

하이퍼바이저의 블록 장치(예: LVM 볼륨, zvol)에 이미지를 쓸 때만 씁니다.

> **경고: 대상 장치를 잘못 고르면 그 디스크의 모든 내용이 지워집니다.** `lsblk`로 장치 이름과 크기를 두 번 확인하세요. 이 명령은 되돌릴 수 없습니다.

```sh
lsblk
sudo dd if=target/image/x86_64/nokos.img of=/dev/<대상 장치> bs=4M conv=fsync status=progress
```

- 장치가 이미지보다 크면 첫 부팅에서 STATE가 장치 끝까지 늘어납니다(재부팅 한 번 더).
- 실제 장비(USB, 노트북, 서버)에 쓰는 것은 아직 의미가 없습니다. 그 장치의 드라이버가 커널에 없어 부팅되지 않습니다.

## 8. nokctl

```sh
nokctl version                                   # nokctl 버전
nokctl --node 127.0.0.1 version                  # 노드의 nokd 버전도
nokctl --node 127.0.0.1 logs nokd --tail 50      # 지난 로그: kernel, nok-init, nokd
nokctl --node 127.0.0.1 logs kernel --follow     # 새 로그를 계속 (한 시간 뒤 노드가 끝냄)
nokctl --node 127.0.0.1 boot-timeline            # 부팅 단계별 시각
nokctl --node 127.0.0.1 reboot                   # 노드 주소를 입력해야 실행
nokctl --node 127.0.0.1 poweroff --yes           # 묻지 않고 실행 (자동화용)
```

디버그 컨테이너(WBS 2.13)는 바꾸는 명령에 admin 인증서가 필요합니다. 실제 이미지 예, 미러, 제한, Docker와 다른 점은 [12절](#12-컨테이너)에 있습니다. `ps`와 `logs`는 reader로 됩니다. 모든 요청은 노드의 감사 로그(`logs nokd`)에 남습니다.

```sh
nokctl --node 127.0.0.1 pull busybox:1.37                        # 받고 레이어까지 풂
nokctl --node 127.0.0.1 run --name dbg busybox:1.37 sleep 3600   # 시작하고 ID를 출력
nokctl --node 127.0.0.1 run --network host --memory 256m --cpus 0.5 -e A=1 busybox:1.37 ip addr
nokctl --node 127.0.0.1 ps                                       # CONTAINER IMAGE STATUS PID COMMAND
nokctl --node 127.0.0.1 stop dbg --timeout 5                     # SIGTERM, 5초 뒤 SIGKILL, 멈출 때까지 기다림
nokctl --node 127.0.0.1 rm dbg                                   # 끝난 컨테이너와 그 파일을 지움
nokctl --node 127.0.0.1 logs dbg --tail 20 -f                   # 마지막 20줄, 그다음 새 줄을 컨테이너가 끝날 때까지
```

| 항목 | 내용 |
|---|---|
| 이미지 | 먼저 `pull`해야 `run`이 됩니다. 레지스트리·미러·인증 정보는 머신 설정 `registries:`([4절](#4-설정-드라이브)) |
| 네트워크 | `none`(기본, lo만) 또는 `host`(노드 네트워크) |
| 사용자 | `-u uid[:gid]` 숫자만. 없으면 이미지의 `User`(숫자일 때) 또는 root |
| 보안 | containerd 기본 capability, no_new_privs, RuntimeDefault seccomp, `/proc`·`/sys` 가림 |
| 이름 | 1~64자 `A-Z a-z 0-9 _ . -`. `kernel`, `nok-init`, `nokd`는 노드 로그 이름이라 쓸 수 없음. 노드당 32개까지 |
| 출력 | 표준 출력·오류가 CRI 로그 `/var/log/pods/nok-debug_<이름>_<이름>/<이름>/0.log`에 쌓임(WBS 2.12, 크기 회전). `rm`이 함께 지움 |

| 옵션 | 기본값 |
|---|---|
| `--node` | 없음. `host`, `host:port`, `IPv6`, `[IPv6]:port`. 기본 포트 50443 |
| `--ca` | `~/.config/nokos/ca.crt` |
| `--cert` | `~/.config/nokos/client.crt` |
| `--key` | `~/.config/nokos/client.key` (권한 0600) |

| 종료 코드 | 뜻 |
|---|---|
| 0 | 성공 |
| 1 | 노드가 오류를 돌려줌, 또는 출력 실패 |
| 2 | 잘못된 사용법, 확인하지 않음, 인증서 파일 문제 |
| 3 | 접속 실패. 인증서가 맞지 않는 경우도 포함 |
| 4 | 권한 부족, 또는 인증서에 이름이나 권한이 없음 |
| 5 | 제한 시간 초과 |

`boot-timeline`은 커널이 시작한 뒤 각 단계까지 걸린 시간을 보여 줍니다.

```text
STAGE               AT    +DELTA  DETAIL
kernel         0.000 s
init.start     1.984 s  +1.984 s
init.mounts    2.004 s  +0.020 s
state.done     2.132 s  +0.128 s  disk
nokd.start     2.168 s  +0.036 s  0.0.0
config.loaded  2.605 s  +0.437 s  machine configuration
api.open       2.611 s  +0.006 s  [::]:50443
network.up     5.546 s  +2.935 s  eth0 10.0.2.15/24
time.sync      6.303 s  +0.757 s
booted 2026-12-10 04:20:11 UTC by the node clock, boot id 3f2a…
```

(값은 `disk-pki` 시험의 한 예입니다.) 단계의 뜻은 [개발 가이드](development.md#부팅-타임라인-wbs-112)에 있습니다.

**시험:** `test vm`의 `net-dhcp`, `disk-pki`, `disk-pki-kept`가 nokctl로 `version`, `logs`, `boot-timeline`, 권한 거부, `reboot`를 확인합니다. `ctr`은 시험용 레지스트리에서 `pull` → `run` → `ps` → `stop` → `rm`과 reader·operator의 거부를 확인합니다.

## 9. 시험

VM 시험은 KVM이 있는 빌드 서버(`nokos-ci`)에서 GitHub Actions로만 돌립니다. 노트북에서는 돌리지 않습니다. 느리고(x86 에뮬레이션), 서버와 결과가 달라질 수 있기 때문입니다.

| 워크플로 | 실행 | 내용 | 시간 |
|---|---|---|---|
| `ci.yml` | 모든 PR, `main` 푸시 | fmt, clippy, 단위 시험, cargo-deny, musl 빌드 | 몇 분 |
| `kvm.yml` | `main` 푸시, 수동 | 빌드 전체, 재현 빌드 확인, `test vm`(23번 부팅) | 약 18분 |
| `fuzz.yml` | 수동만 | 이미지·tar·설정 해석기 퍼징. 회차마다 기본 6시간 | 회차마다 약 6.5시간 |
| `boot-loop.yml` | 수동만 | 디스크 이미지를 100번 부팅, 디스크를 키우고 5번 더 | 약 30분 |

```sh
gh workflow run kvm.yml --ref <브랜치> -f cluster=false
gh workflow run boot-loop.yml --ref main            # 입력: count(기본 100), keep_vars(기본 false)
gh run watch
```

- `boot-loop.yml`의 결과(`boot-loop.md`의 p50·p95·p99, 회차별 CSV)는 Actions 실행 요약과 아티팩트 `boot-loop`에 있습니다.
- 두 KVM 워크플로는 서버에서 동시에 돌지 않습니다(`concurrency: kvm-host`).
- 보안 규칙: [자체 호스팅 러너 보안](ci-runner-security.md). 이 러너 워크플로에는 PR 트리거를 넣지 않습니다.

## 10. 문제 해결

| 증상 (콘솔 또는 nokctl) | 원인 | 해결 |
|---|---|---|
| 펌웨어 화면 뒤 아무것도 안 나옴 | 화면 드라이버가 없음 | 시리얼 콘솔을 봄 |
| `Waiting for root device PARTLABEL=nok-root-a` | 디스크가 virtio-blk가 아님, 또는 이미지가 손상됨 | 디스크 버스를 VirtIO Block으로. `sha256sum -c SHA256SUMS` |
| 펌웨어가 디스크를 못 찾음, 또는 `Access Denied` | Secure Boot가 켜짐 | Secure Boot를 끔 |
| `/var is in memory: ...` | STATE 파티션이 없거나, 다른 데이터가 있거나, 고칠 수 없는 오류 | 로그의 이유와 `/run/nok/var-in-memory`를 봄. 이 부팅의 기록과 받은 인증서는 재부팅하면 사라짐 |
| `management API closed: cannot read /var/lib/nok/pki/ca.crt` | 인증서를 받은 적이 없음 | 설정 드라이브에 `pki/` 세 파일을 넣고 재부팅 |
| `management API certificates not used: ...` | 일부 파일만 있음, 키와 인증서의 짝이 틀림, 64KiB 초과 | 이유를 보고 세 파일을 다시 넣음. 그동안 있던 인증서를 씀 |
| `failed to parse private key ... LibreSSL` | macOS LibreSSL이 만든 짧은 EC 키 (#33) | OpenSSL 3으로 키를 다시 만듦 |
| nokctl 종료 코드 3 | API가 안 열림, 포트가 안 이어짐, 노드 인증서 SAN에 `--node` 주소가 없음, 다른 CA | 콘솔에서 `management API listening` 확인, SAN 확인 |
| nokctl 종료 코드 4 | 클라이언트 인증서의 권한이 낮거나 URI SAN이 없음 | `reboot`·`poweroff`는 `operator` 이상 |
| `time synchronized`가 안 나옴 | 기본 시간 서버(`time.cloudflare.com`)에 닿지 않음 | `config.yaml`의 `time.servers`로 닿는 서버를 지정 |
| 부팅이 펌웨어에서 1분 넘게 멈춤 | 같은 펌웨어 변수 저장소로 60번 넘게 켜면 OVMF가 저장소를 정리하느라 멈춤 (#47, 조사 중) | 기다리면 다음 부팅부터 정상. `cargo xtask vm`은 켤 때마다 변수를 새로 씀 |
| `cargo xtask vm`에서 재부팅하면 QEMU가 끝남 | `-no-reboot`로 실행함 | 같은 명령으로 다시 켬 |

## 11. Phase 1 완료 기준 (G1) 점검표

[계획서 9장](plan.md#phase-1--부팅-가능한-최소-os-v01)의 완료 기준과 그것을 확인한 PR·시험입니다.

| 기준 | 충족한 작업 | 확인한 시험 |
|---|---|---|
| QEMU(UEFI)에서 부팅되는 디스크 이미지 (산출물) | #41 (WBS 1.9) | `test vm`의 `disk-boot`, `disk-again`, `disk-grow`. `disk --check` 재현 빌드 |
| nokctl로 상태 조회 | #25 (1.10), #27 (1.11) | `net-dhcp`, `disk-pki`, `disk-pki-kept`의 `nokctl version` |
| nokctl로 로그 조회 | #25, #27 | 같은 부팅의 `nokctl logs kernel / nok-init / nokd` |
| nokctl로 재부팅 | #23 (1.4), #25, #27 | 같은 부팅의 `operator` 재부팅과 nokd 정상 종료. `reader`는 거부 |
| 디스크 이미지에서 관리 API | #49 | `disk-pki`, `disk-pki-kept` |
| 부팅 100회 반복 무실패 | #46 (1.13) | `boot-loop.yml`을 main(6a5b333)에서 실행: [48477794219](https://github.com/NokOS-dev/NokOS/actions/runs/48477794219), 105회 중 105회 통과. 매 회차 전원 차단, STATE는 1회차부터 같은 UUID, 마지막에 `e2fsck -fn` 문제 없음. `time.sync`까지 p50 5.3초, p99 6.1초 |
| 부팅 단계별 시간 기록 | #44 (1.12) | `nokctl boot-timeline`, `test vm`의 단계 순서 확인, `boot-loop.md`의 단계별 p50·p95·p99 |

단서: 펌웨어 변수를 회차 사이에 이어 쓰면(`keep_vars`) 64·65회차에서 OVMF가 멈춥니다(#47). NokOS가 실행되기 전 펌웨어 단계의 문제라 반복 시험의 기본값에서는 회차마다 변수를 새로 씁니다.

## 12. 컨테이너

Phase 2부터 nokd가 컨테이너를 직접 실행합니다. 지금은 **디버그용 `nokctl` 명령**으로만 다룹니다. 쿠버네티스(kubelet, CRI)는 Phase 3에서 붙습니다. 명령과 옵션의 표는 [8절](#8-nokctl)에 있습니다.

### 이미지 받기와 미러

이미지는 노드가 직접 받습니다. 받은 매니페스트·레이어는 다이제스트를 검사한 뒤에만 저장합니다. 레지스트리 설정은 설정 드라이브의 `registries:`([4절](#4-설정-드라이브))입니다.

```yaml
registries:
  mirrors:
    docker.io: ["https://mirror.example.com"]     # 적힌 순서대로 먼저 시도, 실패하면 다음, 마지막에 원래 레지스트리
    registry.internal: ["http://10.0.0.9:5000"]
  insecure: ["10.0.0.9:5000"]                     # http:// 미러는 여기 있어야 함
  auth:
    ghcr.io: { username: bot, password: "..." }   # 호스트나 레지스트리 이름별
```

| 항목 | 동작 |
|---|---|
| 이름 | `nginx` → `docker.io/library/nginx:latest`. 다이제스트(`이름@sha256:…`)로 고정할 수 있음 |
| 여러 아키텍처 이미지 | 노드의 아키텍처(amd64·arm64)를 고름 |
| 미러가 모두 실패 | 원래 레지스트리로 넘어감. 노드가 인터넷에 나가지 않게 하려면 원래 레지스트리에 닿지 않는 이름을 쓰거나 방화벽으로 막음 |
| 인증 | 토큰(Bearer)과 기본 인증. 자격 증명은 로그에 나오지 않음 |
| 저장 위치 | `/var/lib/nok/images` (STATE 파티션). STATE가 없으면 메모리라 재부팅하면 사라짐 |

### 대표 이미지 실행 예

서버 시험(`apps`)이 하는 것과 같습니다. 포트 매핑이 없으므로 서버는 `--network host`로 노드의 포트를 그대로 씁니다.

```sh
N="--node 127.0.0.1"
nokctl $N pull nginx:1.30-alpine
nokctl $N pull redis:8-alpine
nokctl $N pull postgres:18-alpine
nokctl $N run --name web   --network host nginx:1.30-alpine                 # 노드의 80번 포트
nokctl $N run --name cache --network host redis:8-alpine                    # 6379
nokctl $N run --name db    --network host -e POSTGRES_PASSWORD=secret postgres:18-alpine   # 5432
nokctl $N ps
nokctl $N logs db --tail 20

# 같은 이미지의 클라이언트로 확인 (exec가 없으므로 새 컨테이너로)
nokctl $N run --name ping --network host redis:8-alpine redis-cli -h 127.0.0.1 PING
nokctl $N logs ping            # PONG
nokctl $N rm ping
```

### 제한

| 옵션 | 커널 설정 (cgroup v2) | 넘으면 |
|---|---|---|
| `--memory 256m` | `memory.max`. `memory.oom.group=1`이라 컨테이너 전체가 함께 끝남 | 커널이 죽임. `ps`에 `exited (signal 9, out of memory)` |
| `--cpus 0.5` | `cpu.max` = `50000 100000` | 죽지 않고 느려짐(`cpu.stat`의 `nr_throttled`) |
| `--pids 64` | `pids.max` | 새 프로세스를 만들지 못함 |

컨테이너 안에서 `/sys/fs/cgroup`(읽기 전용)으로 자기 제한과 통계를 볼 수 있습니다.

### nokd가 다시 시작될 때

nokd가 죽거나 다시 시작되어도 컨테이너는 계속 돕니다. 컨테이너 출력 파이프와 종료 코드는 nok-init이 맡아 두고([ADR-016](adr/016-nok-init-보관소-프로토콜.md)), 새 nokd가 `/run/nok/containers`의 상태 파일로 컨테이너를 다시 찾습니다. 그동안 나온 출력도 로그에 빠짐없이 이어집니다. 재부팅하면 컨테이너는 모두 끝납니다.

### Docker와 다른 점

| 항목 | NokOS | Docker |
|---|---|---|
| `no_new_privs` | 항상 켜짐. setuid 프로그램(`sudo`, `su` 등)으로 권한을 얻을 수 없음. `gosu`·`su-exec`처럼 capability로 사용자를 바꾸는 방식은 됨 | 기본 꺼짐 |
| 네트워크 | `none`(lo만)과 `host`만. 브리지·포트 매핑(`-p`) 없음 | 브리지 기본 |
| 볼륨·바인드 마운트 | 없음. 데이터는 컨테이너의 쓰기 층에만 있고 `rm`이 지움 | 있음 |
| `exec`, `attach`, 터미널 | 없음. 확인은 새 컨테이너나 `logs`로 | 있음 |
| 이미지의 사용자 | 숫자(`uid[:gid]`)만. `User: postgres`처럼 이름이면 `-u`로 숫자를 줘야 함 | 이름도 됨 |
| 다시 시작 정책 | 없음. 끝난 컨테이너는 `exited`로 남음 | `--restart` |
| 개수 | 노드당 32개 | 제한 없음 |
| 권한 | 바꾸는 명령은 admin 인증서. 모든 요청이 감사 로그에 남음 | docker 그룹 |

**시험:** `test vm`의 `ctr`(시험용 이미지), `apps`(nginx·redis·postgres, 제한, nokd 강제 종료), `recover`(nokd 재시작 뒤 6만 줄 로그).

## 13. Phase 2 완료 기준 점검표

[계획서 9장](plan.md#phase-2--컨테이너-런타임-내장-v02)의 완료 기준과 그것을 확인한 PR·시험입니다.

| 기준 | 충족한 작업 | 확인한 시험 |
|---|---|---|
| 컨테이너를 실행하는 이미지 (산출물) | #58 (2.8), #84 (2.13) | `test vm`의 `runtime`, `ctr` |
| nginx·redis·postgres 같은 대표 이미지 실행 | #89 (2.14) | `apps`: 다이제스트로 고정한 공식 alpine 이미지를 `pull` → `run`. HTTP 200, `PING`/`SET`/`GET`, `SELECT 1`. KVM [49779945727](https://github.com/NokOS-dev/NokOS/actions/runs/49779945727) |
| nokd를 강제 종료·재시작해도 컨테이너와 로그 유지 | #60 (2.3), #79 (2.11), #83 (2.12), #89 | `apps`: SIGKILL 뒤 세 서버의 PID가 같고 다시 응답, redis 값 유지, 그동안 출력한 3000줄이 모두 로그에. `recover`: 6만 줄 |
| 메모리·CPU 제한 동작 | #72 (2.9), #89 | `apps`: `--memory 32m` 초과 → `exited (signal 9, out of memory)`. `--cpus 0.2` → `cpu.max` `20000 100000`, `nr_throttled` > 0 |
| 이미지 파서 퍼징 24시간 무충돌 | #80 (2.7), #90 | `fuzz.yml` `rounds=4`: 6시간 × 4회차를 이어서, 대상 10개 모두 `ok`(충돌·누수·시간 초과 없음). 말뭉치 41M → 78M. [49788345290](https://github.com/NokOS-dev/NokOS/actions/runs/49788345290) |
