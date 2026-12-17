# NokOS (가칭)

> 최소 리눅스 커널 위에 Rust 바이너리 하나, 그 바이너리가 곧 쿠버네티스 노드인 OS.

NokOS는 Rust로 작성한 **쿠버네티스 워커 노드 전용 불변 OS**입니다. containerd·shim·runc를 따로 올리지 않고 컨테이너 런타임과 CRI 서버를 OS 코어(`nokd`)에 내장해, 기존 컨테이너 OS(Talos 등)보다 빠른 노드 기동, 낮은 노드 오버헤드, 높은 Pod 밀도를 수치로 증명하는 것을 목표로 합니다.

## 현재 상태

**Phase 2 (컨테이너 런타임 내장)** 의 작업(WBS 2.1~2.14)을 마쳤습니다. 이미지 파서 퍼징 24시간도 충돌 없이 끝났습니다. 노드가 공식 nginx·redis·postgres 이미지를 받아 실행합니다.

- 읽기 전용 erofs 루트, Rust PID 1(`nok-init`), STATE 파티션(`/var`) 자동 포맷·확장
- `nokd`: 설정 드라이브, DHCP·정적 IP, SNTP, mTLS 관리 API, 부팅 타임라인
- 컨테이너: 직접 구현한 OCI 런타임(ADR-004), 이미지 받기(미러·인증·다이제스트 검사), overlayfs, cgroup v2 제한, seccomp·capability 기본값, CRI 로그. nokd가 죽어도 컨테이너와 로그가 유지됨(ADR-016)
- `nokctl`: 버전, 로그, 부팅 타임라인, 재부팅, 전원 끄기, 디버그 컨테이너 `pull`·`run`·`ps`·`logs`·`stop`·`rm`
- 쿠버네티스(kubelet, CRI 서버)는 아직 없습니다(Phase 3). 커널에 virtio 드라이버만 있어 실제 장비에서는 아직 부팅되지 않습니다.

완료 기준 점검표: [Phase 1 (G1)](docs/guide.md#11-phase-1-완료-기준-g1-점검표), [Phase 2](docs/guide.md#13-phase-2-완료-기준-점검표). 컨테이너 사용법은 [빌드·실행 가이드 12절](docs/guide.md#12-컨테이너)에 있습니다.

## 빠른 시작

```sh
cargo test --workspace
cargo xtask build        # nok-init, nokd, nokctl을 musl 정적 바이너리로 빌드
```

디스크 이미지를 만들어 켜려면 [빌드·실행 가이드](docs/guide.md)를, 코드를 고치려면 [개발 가이드](docs/development.md)를 보세요.

> **macOS의 `openssl`(LibreSSL)로 만든 EC 키:** 약 256개에 1개꼴로 nokd와 nokctl이 읽지 못합니다. 그런 키는 다시 만들거나, OpenSSL 3으로 만드세요. 시험은 이런 키를 알아서 다시 만듭니다.

## 문서

- [빌드·실행 가이드](docs/guide.md) — 디스크 이미지 빌드, 설정 드라이브, 인증서, QEMU 실행, nokctl, 문제 해결
- [개발 계획서](docs/plan.md) — 목표, 아키텍처, 로드맵, WBS
- [개발 가이드](docs/development.md) — 개발 환경, 테스트, 빌더 컨테이너, 내부 동작, 테스트 클러스터, CI
- [자체 호스팅 러너 보안](docs/ci-runner-security.md)
- [아키텍처 결정 기록(ADR)](docs/adr/) — 초기 13건 모두 승인(004는 Phase 2 초에 비교 후 결정), 새 결정은 [템플릿](docs/adr/000-template.md)을 복사해 작성

## 라이선스

유저스페이스는 [Apache License 2.0](LICENSE)입니다. eBPF 프로그램은 GPL 호환 이중 라이선스로 둘 예정입니다 (ADR-013).
