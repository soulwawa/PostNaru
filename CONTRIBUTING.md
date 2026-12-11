# 기여하기

버그 제보에는 PostNaru 버전, 사용한 연결 방식(`api` 또는 `imap`), 운영체제·CPU, 실행한 명령과 고정 오류 코드를 적어 주세요. 메일 원문·첨부·계정 주소·메시지 ID·개인 설정·토큰은 제외해 주세요. 재현 예제가 필요하면 `tests/fixtures/`와 같이 합성 데이터를 사용합니다. 보안 문제는 [비공개 제보 안내](SECURITY.md)를 따릅니다.

## 개발 환경

Docker Compose·Buildx를 사용합니다. 확인한 실행 환경은 Linux arm64 컨테이너입니다. 저장소 루트에서 다음 두 명령을 실행하세요.

```sh
./scripts/verify.sh
./scripts/container-test.sh
```

첫 명령은 Rust 포맷, Clippy, 계정 설정과 동기화 동작의 단위·통합 시험을 실행합니다. 두 번째는 임시 합성 볼륨으로 컨테이너 교체·잠금·종료를 시험하고 이 실행에서 만든 컨테이너·볼륨·이미지 태그를 정리합니다. 두 명령 모두 운영용 `postnaru:local`을 사용하지 않습니다. 로컬 시험에 메일 계정은 필요하지 않습니다. `cargo test -- --ignored`에는 실계정용 시험도 있으므로 위 스크립트로 개별 시험을 실행하세요.

Rust를 직접 사용하는 경우 `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`를 실행할 수 있습니다. MIME fixture는 CRLF까지 원문으로 비교합니다. 동기화 동작을 바꿀 때는 기존 메일, 단방향 읽음, 재시도 중 중복 방지에 영향을 주는지 합성 시험으로 확인해 주세요.

PR에는 변경 이유와 실제 실행한 시험을 적어 주세요. 프로젝트 코드는 [MIT](LICENSE)로 배포합니다. 의존성을 변경하면 `Cargo.lock`, [라이선스 목록](docs/dependency-licenses.tsv), [배포 고지](THIRD_PARTY_NOTICES.txt)를 함께 확인하세요.

커밋 전에는 공개할 파일을 스테이징한 뒤 `./scripts/check-public.sh`를 실행하세요. Git 제외 규칙에 걸린 파일의 강제 추가를 탐지하고, 스테이징한 내용만 별도로 추출해 Gitleaks로 검사합니다. 검사 후 파일을 수정했다면 다시 스테이징하고 검사해야 합니다.
