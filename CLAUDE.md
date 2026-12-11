# CLAUDE.md — 에이전트 공통 규칙

## 프로젝트 개요

NokOS(가칭): Rust로 작성한 쿠버네티스 워커 노드 전용 불변 OS. 최소 리눅스 커널 + Rust PID 1(`nok-init`) + 노드 데몬(`nokd`) 세 층.
현재 **Phase 1 (부팅 가능한 최소 OS)** 진행 중. 작업 전에 `docs/plan.md`와 `docs/adr/`를 먼저 읽을 것.

## 작업 원칙

- 계획서와 ADR에 없는 설계 변경은 먼저 ADR 초안(`docs/adr/NNN-제목.md`, 템플릿 복사)을 제안하고 승인받은 뒤 구현한다. 바뀐 결정은 기존 ADR을 고치지 않고 새 ADR로 대체한다.
- 한 번에 하나의 작은 변경. 관련 없는 리팩터링을 섞지 않는다.
- 문서는 한국어, 코드 식별자와 주석은 영어.
- 커밋 메시지는 Conventional Commits 형식(`feat(nok-init): ...`, `fix:`, `docs:` 등)을 따른다. 변경 이력이 여기서 자동 생성된다.

## 개발 환경

| 환경 | 내용 | 쓰임 |
|---|---|---|
| 로컬 개발 머신 | macOS (Apple Silicon), Docker | 코드 작성, 빌드·테스트, musl 정적 빌드, 로컬 빌더 컨테이너 |
| 빌드·CI 서버 `nokos-ci` | Proxmox 위 Ubuntu Server 26.04.1 VM, x86_64, 8 vCPU(i7-8700K), 메모리 10GB, HDD 300GB, 중첩 KVM(`/dev/kvm`) 동작, Tailscale로 접속 | GitHub Actions 자체 호스팅 러너 (라벨 `self-hosted, linux, x64, kvm`) 전용 |
| GitHub 기본 러너 | `ubuntu-24.04` | PR 검사 (`.github/workflows/ci.yml`) |

- **에이전트는 `nokos-ci` 서버에 SSH로 접속하지 않는다.** 서버에서 명령을 실행하거나 파일을 바꾸지 않는다. 서버 설정이 필요하면 `scripts/`에 스크립트를 만들고 사람이 실행하도록 안내한다.
- **리눅스 전용 작업은 CI를 통해서만 한다.** KVM이 필요한 작업(VM 부팅 테스트, 테스트 클러스터, x86_64 빌더 이미지 빌드)은 `.github/workflows/kvm.yml`을 통해 실행하고 결과는 Actions 로그로 확인한다 (`gh workflow run kvm.yml`, `gh run watch`). 로컬 빌더 컨테이너는 KVM이 필요 없는 확인(테스트, cargo-deny)에만 쓴다.
- 서버 메모리가 10GB이므로 테스트 VM은 한 대당 2~3GB, 동시에 컨트롤 플레인 1대 + 워커 1대가 기본이다. 이 한도를 늘리는 변경은 먼저 확인을 받는다.
- 자체 호스팅 러너 보안 규칙은 `docs/ci-runner-security.md`를 따른다. 자체 호스팅 러너 워크플로에 `pull_request`·`pull_request_target` 트리거를 추가하지 않는다.

## 자주 쓰는 명령

- 검사: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo nextest run --workspace`
- OS 바이너리 musl 정적 빌드: `cargo xtask build [--arch aarch64]`
- 빌더 컨테이너 안에서 실행: `cargo xtask builder run <명령>`
- 자세한 내용은 `docs/development.md`

## Rust 규칙

- 툴체인은 `rust-toolchain.toml`로 고정, edition 2024. 임의로 버전을 바꾸지 않는다.
- 빌드 타깃: `x86_64-unknown-linux-musl` (2차 `aarch64-unknown-linux-musl`), 정적 링크.
- 커밋 전 반드시 통과: 위 검사 명령 세 가지. 의존성을 바꿨으면 `cargo deny check`도.
- `unsafe`는 꼭 필요한 곳에만, 바로 위에 `// SAFETY:` 주석으로 근거를 적는다. unsafe가 들어간 PR은 머지 전에 두 번 검토한다: ① 사람 리뷰어 1명(저장소 관리자)의 승인 ② 코드를 쓴 에이전트와 다른 AI의 리뷰 1회(오케스트레이터 검토, `/security-review` 등). AI 리뷰 결과는 unsafe 위치마다 판단을 PR 댓글로 남긴다. 함께할 사람 리뷰어가 생기면 사람 2명 승인으로 되돌린다.
- 오류: 라이브러리 크레이트는 `thiserror`, `anyhow`는 바이너리 경계에서만.
- **nok-init(PID 1)**: 죽으면 커널 패닉. `unwrap`·`expect`·`panic!` 계열 금지, 비동기 런타임(tokio) 금지, 단일 스레드 이벤트 루프(epoll/signalfd/pidfd), 외부 크레이트 최소화(rustix 중심).
- **nokd**: 언제든 재시작될 수 있다고 가정. 상태는 원자적 쓰기(임시 파일 + rename)로 `/run/nok`(휘발), `/var/lib/nok`(영속)에 저장.
- 로그·메트릭은 `nok-telemetry`를 통해서만 초기화한다(`NOK_LOG` 환경 변수).
- 외부 입력(OCI 매니페스트, tar, 머신 설정, CRI·관리 API 요청)을 다루는 파서는 퍼징 대상으로 설계한다.
- 공통 의존성은 루트 `Cargo.toml`의 `[workspace.dependencies]`에 두고 크레이트에서는 `.workspace = true`로 쓴다. 새 의존성(crate) 추가는 이유를 설명하고 승인을 받는다 (cargo-deny·cargo-vet 대상).

## 저장소 규칙

- 구조는 `docs/plan.md` 7장(저장소 구조)을 따른다: `crates/`, `kernel/`, `image/`, `xtask/`, `bench/`, `tests/`, `ebpf/`, `docs/adr/`.
- 빌드·이미지·VM 실행은 `cargo xtask <명령>`으로 자동화한다. 별도 셸 스크립트를 늘리지 않는다. 예외: 호스트 준비 스크립트(`scripts/`)는 사람이 서버에서 직접 실행하는 용도로 둔다.
- 커널 소스, `target/`, 디스크 이미지(`*.img`, `*.qcow2`)는 커밋하지 않는다. 커널 설정 조각(`kernel/*.config`)은 커밋한다.
- `main`에 직접 푸시하지 않는다. 브랜치에서 작업 후 PR.
- 파괴적인 명령(`rm -rf`, `git push --force`, `dd` 등)은 실행 전 반드시 확인을 받는다.
