# CRI v1 proto

`runtime/v1/api.proto`는 쿠버네티스 CRI API를 복사한 것입니다(#94 결정 1). 생성 코드는 `cargo xtask proto`로 만들어 `src/generated/`에 커밋합니다.

| 항목 | 값 |
|---|---|
| 출처 | [kubernetes/cri-api](https://github.com/kubernetes/cri-api) `pkg/apis/runtime/v1/api.proto` |
| 태그 | v0.37.4 (커밋 `fde28e57d32ba786c7036232b96d22ffeede0b6f`), kubelet 1.37.4와 같은 마이너 |
| 라이선스 | Apache-2.0 (파일 머리의 고지문 그대로) |
| 원본 sha256 | `2c7edecdbaf78654993892af3de3d5660da051f11db207c0b27638e30bdfa131` |
| 고친 뒤 sha256 | `cdc14a3e5adc1bc510df26eef4b9b6523fa95f9509ee9004644e2527ec671e99` |

## 원본과 다른 점

`AuthConfig`의 네 필드(`password`, `auth`, `identity_token`, `registry_token`)에서 `[debug_redact = true]`를 지웠습니다. 나머지는 원본과 같습니다.

- 이유: 빌더 이미지의 protoc(Debian 패키지)가 이 옵션(protobuf 22에서 생김)을 몰라 컴파일하지 못합니다. 빌더 protoc는 그대로 두기로 했습니다(#94, 2026-12-19 승인).
- 영향: 이 옵션은 protobuf의 텍스트 출력에서 값을 가리는 것뿐이고, 전송 형식(wire format)은 같습니다. prost가 만드는 코드는 이 옵션을 쓰지 않습니다. 비밀 값을 로그에 남기지 않는 일은 우리 코드가 맡습니다.

## 올리는 방법

kubelet 마이너를 올릴 때 같은 태그의 `api.proto`로 바꾸고, 위 표(태그, 커밋, sha256 두 개)를 고치고, 같은 옵션을 다시 지운 뒤 `cargo xtask builder run cargo xtask proto`를 실행합니다. 원본과의 차이(새 RPC·필드)는 PR에 적습니다.

## NRI v0.12.2

`nri/api.proto`는 cri-tools v1.37.0 소스에 포함된 [containerd NRI v0.12.2 API](https://github.com/kubernetes-sigs/cri-tools/blob/13496db06e3f6636a0855977dd86344698dfc501/vendor/github.com/containerd/nri/pkg/api/api.proto)의 원본입니다. Apache-2.0 고지문을 포함하며 파일 SHA-256은 `b0dd9ea3b722e6e4a8d626a5164d4dfc1e72ffd176e7633cff3a70fd061cbc09`입니다.

`cargo xtask proto`는 Prost 메시지만 `src/generated/nri.pkg.api.v1alpha1.rs`에 생성합니다. 서비스는 ADR-024의 NRI mux와 ttrpc 0.10.1을 통해 연결합니다. ttrpc 자체의 Prost 메시지 빌드에도 `protoc`가 필요합니다.
