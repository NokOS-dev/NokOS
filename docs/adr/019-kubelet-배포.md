# ADR-019: kubelet 배포

- 상태: 승인됨
- 날짜: 2026-12-19
- 결정자: hp657 (#94)

## 배경

ADR-009는 Phase 3~5에 업스트림 kubelet을 rootfs에 넣고 nok-init가 감독하기로 했다. 그런데 공식 kubelet 바이너리(v1.37.4 amd64, 약 61 MB)는 **glibc 동적 링크**(`/lib64/ld-linux-x86-64.so.2`)다. NokOS rootfs에는 libc가 없어 그대로는 실행할 수 없다.

3.3 spike(버리는 브랜치 `spike/3.3-kubelet`, [실행 50399764879](https://github.com/NokOS-dev/NokOS/actions/runs/50399764879))에서 공식 소스 tarball(sha256 고정)과 Go 1.26.11로 `CGO_ENABLED=0 go build -trimpath -buildvcs=false -tags=selinux,notest,grpcnotrace`를 해 보았다.

| 항목 | 우리 빌드 | 공식 빌드 |
|---|---|---|
| 파일 크기 | 61,284,478 B | 61,337,865 B |
| erofs lz4hc | 28,897,280 B (27.6 MiB) | 28,934,144 B |
| 동적 링크 | 없음(INTERP/DYNAMIC 0개) | glibc |
| 재현성 | 캐시를 따로 두고 두 번 빌드해도 같은 바이트 | — |
| 빌드 시간 | 약 2분(8 vCPU) | — |

- 처음 빌드가 92 MB였던 이유는 빌드 태그였다. 공식과 같은 태그를 쓰면 크기 차이가 없다.
- libc·셸·mount가 없는 빈 이미지에서 `--version`이 동작하고, standalone 시작은 CRI 연결 확인까지 간다(소켓이 없어 exit 1, 예상한 결과).
- kubelet(mount-utils)은 `mount`·`umount`를 외부 명령으로 실행한다. 없으면 로그에 `Detected umount with unsafe 'not mounted' behavior`를 남기고 덜 안전한 방식으로 계속한다. Secret·ConfigMap 같은 tmpfs 볼륨도 `mount`로 마운트한다.

## 고려한 선택지

1. **소스에서 정적 빌드(CGO_ENABLED=0)** — 장점: libc 없는 rootfs를 지킨다. 크기 부담 없음, 재현 가능. 단점: 빌드에 Go 툴체인과 인터넷(소스, Go)이 필요하다.
2. **공식 동적 바이너리 + glibc 로더·라이브러리 동봉** — 장점: 공식 바이너리 그대로. 단점: "libc 없는 최소 rootfs"를 깬다. glibc 보안 갱신을 따라가야 한다.
3. **Talos처럼 kubelet을 특권 시스템 컨테이너로** — 장점: rootfs와 분리. 단점: ADR-009와 다르다. 이미지 받기 전에는 kubelet이 못 뜬다.

호스트의 `mount`·`umount`:

- **a. 작은 Rust 도우미를 rootfs에 넣음** — kubelet이 기대하는 안전한 동작과 tmpfs 볼륨을 지원한다. 지원할 인자는 kubelet이 실제로 쓰는 것만으로 좁힌다.
- **b. 넣지 않고 CSI·볼륨 쪽으로 넘김** — 코드가 없다. 하지만 Secret·ConfigMap 볼륨(P0)이 tmpfs 없이 동작하고 umount가 덜 안전한 방식으로 바뀐다.

## 결정

**선택지 1과 a.**

- kubelet은 공식 소스 tarball(`dl.k8s.io/<버전>/kubernetes-src.tar.gz`)과 Go 툴체인을 **버전과 sha256으로 고정**하고, 공식과 같은 빌드 태그(`selinux,notest,grpcnotrace`)로 `CGO_ENABLED=0 go build -trimpath -buildvcs=false` 한다. 첫 버전은 1.37.4, Go 1.26.11.
- 빌드는 `cargo xtask`로 자동화하고, 받은 파일과 결과는 `NOK_CACHE_DIR`에 버전별로 캐시한다. x86_64 빌드는 서버(kvm.yml)에서만 한다.
- 결과를 rootfs에 넣고 nok-init가 감독한다(ADR-009). cgroup 드라이버는 kubelet 설정에 쓰지 않고 CRI `RuntimeConfig`로 알린다.
- 버전 올리기: kubelet 마이너를 올릴 때 CRI proto(cri-api)도 같은 태그로 올리고, 해시 3개(소스, Go, 비교용 공식 바이너리)를 함께 바꾼다.
- **호스트에 작은 Rust `mount`·`umount` 도우미를 넣는다.** 바이너리 형태(nokd 멀티콜 또는 별도 바이너리)와 인자 범위는 3.4에서 정한다.
- 정적 빌드가 안 되는 버전이 나오면 선택지 2로 물러서는 새 ADR을 쓴다.
- Go 바이너리의 라이선스 고지문은 rootfs `/usr/share/licenses`에 넣는다(ADR-013).

## 결과

- 쉬워지는 것: libc 없는 rootfs를 유지하면서 업스트림 kubelet을 그대로 쓴다. 같은 커밋이면 같은 바이트가 나온다.
- 어려워지는 것: rootfs가 erofs 기준 약 28 MiB 늘어난다(이미지 크기 목표를 다시 볼 때 이 수치를 쓴다). 빌드에 Go 툴체인과 인터넷이 필요하다.
- 이후 할 일: 3.4 `mount`·`umount` 도우미, 3.9 xtask 빌드·rootfs 포함·KubeletConfiguration 생성·nok-init 감독.

## 참고

- 이슈 #94 결정 5, 3.3 spike 결과 댓글
- ADR-009 노드 에이전트, ADR-013 라이선스
- 계획서 5.8
