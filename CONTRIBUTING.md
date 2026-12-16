# 기여하기

버그를 제보할 때는 PostNaru 버전, 연결 방식(`api` 또는 `imap`), 운영체제와 CPU, 실행한 명령, 화면에 나온 오류 코드를 알려 주세요.

실제 메일이나 첨부파일, 계정 주소, 메시지 ID, 개인 설정, 토큰은 올리지 마세요. 재현에 필요한 데이터는 `tests/fixtures/`의 예시처럼 직접 만들어 주세요. 보안 문제는 [비공개로 제보](SECURITY.md)해 주세요.

## 개발 환경

Linux arm64 컨테이너에서 Docker Compose와 Buildx로 검증했습니다. 저장소 루트에서 다음 두 명령을 실행하세요.

```sh
./scripts/verify.sh
./scripts/container-test.sh
```

- `verify.sh`는 Rust 코드 형식과 Clippy 경고를 검사하고 계정 설정과 동기화 동작을 단위·통합 테스트로 확인합니다.
- `container-test.sh`는 시험용 볼륨에서 컨테이너 교체, 잠금, 종료를 확인한 뒤 직접 만든 컨테이너, 볼륨, 이미지 태그를 정리합니다.

두 스크립트 모두 운영 이미지 `postnaru:local`이나 실제 계정을 쓰지 않습니다. `cargo test -- --ignored`는 실제 계정을 쓰는 시험도 실행하므로 위 스크립트를 사용하세요.

Rust 개발 환경에서는 `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`를 직접 실행해도 됩니다. MIME 예제는 줄바꿈(CRLF)까지 비교합니다.

동기화 코드를 바꿨다면 시험 메일로 기존 메일 처리, Gmail에서 네이버로의 읽음 반영, 재시도 시 중복 방지를 확인하세요.

PR에는 변경 이유와 실제 실행한 시험을 적어 주세요. 프로젝트 코드는 [MIT](LICENSE)로 배포합니다. 의존성을 변경하면 `Cargo.lock`, [라이선스 목록](docs/dependency-licenses.tsv), [배포 고지](THIRD_PARTY_NOTICES.txt)를 함께 확인하세요.

## Rust 의존성 확인

[Rust dependency audit](.github/workflows/rust-audit.yml)는 푸시와 PR마다, 그리고 매주 월요일 오전 9시 17분(한국 시간)에 실행됩니다. 기본 브랜치에서는 Actions에서도 직접 실행할 수 있습니다. RustSec 권고와 crates.io의 배포 철회 여부를 확인하려면 인터넷 연결이 필요합니다.

같은 검사를 로컬에서 하려면 저장소 루트에서 실행하세요.

```sh
cargo install cargo-audit --version 0.23.0 --locked
cargo audit --file Cargo.lock --deny unsound --deny yanked
```

취약점, 메모리 안전성 문제(`unsound`), 배포 철회(`yanked`)가 발견되면 검사에 실패합니다. 유지보수 중단(`unmaintained`)은 경고로 남깁니다. `cargo tree -i 패키지명 --locked`로 어떤 라이브러리가 해당 패키지를 사용하는지 확인하세요. 패키지 조회 오류가 있으면 검사 결과가 불완전하므로 연결을 확인한 뒤 다시 실행하세요.

## 공개 파일 확인

공개할 파일을 스테이징하고 커밋 전에 `./scripts/check-public.sh`를 실행하세요. Git이 무시하는 파일을 강제로 추가했는지 확인하고 스테이징한 내용만 Gitleaks로 검사합니다. 파일을 고쳤다면 다시 스테이징하고 검사하세요.
