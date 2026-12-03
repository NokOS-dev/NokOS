# ADR-003: cgroup 방식

- 상태: 승인됨
- 날짜: 2026-12-03
- 결정자: hp657

## 배경

컨테이너 자원 제어에 cgroup이 필요하다. NokOS에는 systemd가 없다.

## 고려한 선택지

1. **cgroup v2 전용, cgroupfs 드라이버** — systemd 없이 직접 관리. v1 노드는 지원 불가.
2. **systemd cgroup 드라이버** — 쿠버네티스 권장 구성이지만 systemd 의존이 생김.

## 결정

cgroup v2 전용으로 하고 cgroupfs 드라이버를 쓴다. kubelet 설정은 `cgroupDriver: cgroupfs`이고, 컨테이너 cgroup은 kubelet이 넘기는 cgroup_parent 아래에 만든다.

## 결과

cgroup v1 호스트는 지원하지 않는다. PSI 등 v2 전용 지표를 축출·통계에 바로 쓸 수 있다.

## 참고

- [개발 계획서](../plan.md) 14장
