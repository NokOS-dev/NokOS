# 시험용 매니페스트

이 폴더의 JSON은 OCI image-spec과 Docker Registry HTTP API v2 문서의 구조를 따라 **직접 만든 것**입니다(#66 결정 6). 실제 이미지에서 받은 것이 아니므로 다이제스트는 아무 값이고, 저작권 표기가 필요 없습니다.

| 파일 | 내용 |
|---|---|
| `oci-index.json` | linux/amd64, linux/arm64/v8, linux/arm/v7, attestation(`unknown/unknown`), 서명 아티팩트, windows 항목 |
| `oci-manifest.json` | gzip·zstd·비압축 레이어(sha512 하나), `subject`와 모르는 필드 |
| `docker-manifest.json` | Docker v2 schema2 매니페스트 |
| `docker-list.json` | Docker 매니페스트 리스트: amd64 v3, amd64(variant 없음), arm64 v8 |
| `docker-config.json` | Docker config. `null`인 목록, 쓰지 않는 필드(history 등) |
| `schema1.json` | 지원하지 않는 schema1 |
| `tls/ca.crt`, `tls/server.crt`, `tls/server.key` | 가짜 레지스트리 시험용 CA와 서버 인증서(127.0.0.1, localhost). RSA 2048, 2126년까지. **시험 전용이며 비밀이 아닙니다.** `openssl`로 만들었습니다(#69) |
