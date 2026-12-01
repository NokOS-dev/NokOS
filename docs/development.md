# 개발 가이드

새 개발자가 이 문서만 보고 빌드와 테스트를 돌릴 수 있게 하는 것이 목표입니다 (Phase 0 완료 기준).

## 1. 준비물

| 도구 | 용도 | 비고 |
|---|---|---|
| [rustup](https://rustup.rs) | Rust 툴체인 | 버전·타깃은 `rust-toolchain.toml`이 자동으로 맞춤 |
| Docker | 빌더 컨테이너 | 리눅스 전용 도구(erofs, veritysetup, QEMU 등)는 빌더 안에서 실행 |
| QEMU | VM 실행 | 빌더 이미지에 포함. 리눅스 호스트에서는 KVM 권장 |

macOS(Apple Silicon 포함)에서도 Rust 빌드·테스트와 musl 정적 빌드가 됩니다. musl 타깃은 `rust-lld`로 링크하므로 별도 크로스 링커가 필요 없습니다(`.cargo/config.toml`).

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

빌더 안의 빌드 산출물은 호스트와 섞이지 않도록 `target/builder/`에 생깁니다.

## 4. VM 실행

```sh
cargo xtask vm --kernel path/to/bzImage --initrd path/to/initramfs.cpio.gz
cargo xtask vm --kernel bzImage --dry-run         # QEMU 명령만 출력
```

`/dev/kvm`이 있으면 KVM 가속, 없으면 TCG(소프트웨어 에뮬레이션)로 실행합니다. 디스크 이미지 조립(`xtask disk`)은 Phase 1에서 추가되며, 그 전에는 배포판 커널로 nok-init를 띄워 볼 수 있습니다(계획서 10장 우회로).

## 5. xtask 명령 현황

| 명령 | 상태 |
|---|---|
| `cargo xtask build` | 동작 |
| `cargo xtask vm` | 동작 (커널 직접 지정) |
| `cargo xtask builder image / run` | 동작 |
| `cargo xtask cluster up/down/status` | 미구현 (WBS 0.7, KVM 리눅스 호스트 필요) |
| `kernel`, `rootfs`, `uki`, `disk`, `test vm`, `bench` | Phase 1 이후 |

## 6. 저장소 구조

```text
crates/      # nok-init, nokd, nokctl과 라이브러리 크레이트
xtask/       # 빌드·이미지·VM 자동화
builder/     # 빌더 컨테이너 정의
docs/        # 계획서, ADR, 가이드
```

전체 목표 구조는 [계획서 7장](plan.md#저장소-구조)을 참고하세요.

## 7. 규칙

- 설계 결정은 [ADR](adr/)로 남깁니다.
- 커밋 메시지는 [Conventional Commits](https://www.conventionalcommits.org/) 형식입니다. 예: `feat(nok-init): mount cgroup2`
- 로그 수준은 `NOK_LOG` 환경 변수로 조정합니다(`RUST_LOG`와 같은 문법). 예: `NOK_LOG=debug`
