# NokOS (가칭)

> 최소 리눅스 커널 위에 Rust 바이너리 하나, 그 바이너리가 곧 쿠버네티스 노드인 OS.

NokOS는 Rust로 작성한 **쿠버네티스 워커 노드 전용 불변 OS**입니다. containerd·shim·runc를 따로 올리지 않고 컨테이너 런타임과 CRI 서버를 OS 코어(`nokd`)에 내장해, 기존 컨테이너 OS(Talos 등)보다 빠른 노드 기동, 낮은 노드 오버헤드, 높은 Pod 밀도를 수치로 증명하는 것을 목표로 합니다.

## 현재 상태

**Phase 1 (부팅 가능한 최소 OS)** 개발 중입니다. `nok-init`이 가상 머신에서 PID 1로 부팅해 초기 마운트와 로그까지 처리합니다(NokOS 커널 사용). 아직 설치할 수 있는 디스크 이미지는 없습니다.

Phase 0의 작업(WBS 0.1~0.7)은 끝났습니다. 남은 것은 완료 기준 확인(새 개발자가 문서만 보고 1시간 안에 빌드와 테스트 실행)입니다.

## 빠른 시작

```sh
cargo test --workspace
cargo xtask build        # nok-init, nokd, nokctl을 musl 정적 바이너리로 빌드
```

자세한 내용은 [개발 가이드](docs/development.md)를 보세요.

> **macOS의 `openssl`(LibreSSL)로 만든 EC 키:** 약 256개에 1개꼴로 nokd와 nokctl이 읽지 못합니다. 그런 키는 다시 만들거나, OpenSSL 3으로 만드세요. 시험은 이런 키를 알아서 다시 만듭니다.

## 문서

- [개발 계획서](docs/plan.md) — 목표, 아키텍처, 로드맵, WBS
- [개발 가이드](docs/development.md) — 빌드, 테스트, 빌더 컨테이너, VM 실행, 테스트 클러스터, CI
- [자체 호스팅 러너 보안](docs/ci-runner-security.md)
- [아키텍처 결정 기록(ADR)](docs/adr/) — 초기 13건 중 12건 승인(004는 Phase 2 초 결정), 새 결정은 [템플릿](docs/adr/000-template.md)을 복사해 작성

## 라이선스

유저스페이스는 [Apache License 2.0](LICENSE)입니다. eBPF 프로그램은 GPL 호환 이중 라이선스로 둘 예정입니다 (ADR-013).
