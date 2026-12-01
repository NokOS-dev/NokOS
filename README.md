# NokOS (가칭)

> 최소 리눅스 커널 위에 Rust 바이너리 하나, 그 바이너리가 곧 쿠버네티스 노드인 OS.

NokOS는 Rust로 작성한 **쿠버네티스 워커 노드 전용 불변 OS**입니다. containerd·shim·runc를 따로 올리지 않고 컨테이너 런타임과 CRI 서버를 OS 코어(`nokd`)에 내장해, 기존 컨테이너 OS(Talos 등)보다 빠른 노드 기동, 낮은 노드 오버헤드, 높은 Pod 밀도를 수치로 증명하는 것을 목표로 합니다.

## 현재 상태

**Phase 0 (준비)** — Cargo 워크스페이스와 크레이트 뼈대, 빌드 자동화(xtask), 빌더 컨테이너, CI를 갖췄습니다. 아직 부팅되는 OS는 없습니다.

## 빠른 시작

```sh
cargo test --workspace
cargo xtask build        # nok-init, nokd, nokctl을 musl 정적 바이너리로 빌드
```

자세한 내용은 [개발 가이드](docs/development.md)를 보세요.

## 문서

- [개발 계획서](docs/plan.md) — 목표, 아키텍처, 로드맵, WBS
- [개발 가이드](docs/development.md) — 빌드, 테스트, 빌더 컨테이너, VM 실행, 테스트 클러스터, CI
- [자체 호스팅 러너 보안](docs/ci-runner-security.md)
- [아키텍처 결정 기록(ADR)](docs/adr/) — 초기 13건 제안 상태, 새 결정은 [템플릿](docs/adr/000-template.md)을 복사해 작성

## 라이선스

유저스페이스는 [Apache License 2.0](LICENSE)입니다. eBPF 프로그램은 GPL 호환 이중 라이선스로 둘 예정입니다 (ADR-013).
