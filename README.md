# PostNaru

**네이버 메일도 Gmail에서 한 번에 확인하세요.**

네이버로 온 메일을 Gmail 받은편지함에서 바로 읽을 수 있습니다. 읽음 표시도 네이버에 자동으로 반영됩니다.

Apple Silicon Mac과 Linux arm64를 지원합니다. 연동하려면 Docker를 켜 두세요. [설치 조건](docs/installation.md#실행-환경) · [업데이트 방법](docs/operations.md#백업-복원-업데이트)

## AI에게 설치 맡기기

터미널을 사용할 수 있는 AI에게 아래 문장을 보내세요. [AI용 설치 지침](docs/ai-setup.md)

```text
https://github.com/soulwawa/PostNaru 설치를 준비해 줘.
기존 폴더가 있으면 그대로 쓰고, 없으면 클론해 줘.
docs/ai-setup.md에 따라 진행하고 기존 설정과 연동 이력은 보존해 줘.
두 계정의 주소와 앱 비밀번호는 내가 .env에 입력할게.
저장했다고 하면 연결만 확인하고 멈춰 줘. 연동은 내가 직접 시작할게.
```

## 직접 설치하기

네이버에서 IMAP을 켜고 [두 계정의 앱 비밀번호](docs/installation.md#앱-비밀번호-준비)를 준비하세요. 처음 설치할 때만 아래 명령을 실행하세요.

```sh
git clone https://github.com/soulwawa/PostNaru.git &&
  cd PostNaru &&
  ./scripts/check-platform.sh &&
  (umask 077 && cp -n .env.example .env)
```

[`.env` 파일](docs/installation.md#계정-입력)에 두 계정의 주소와 앱 비밀번호를 입력하세요. **비밀번호는 채팅에 보내지 마세요.**

## 연동 시작

준비가 끝나면 터미널의 `PostNaru` 폴더에서 직접 연동을 시작하세요.

```sh
./scripts/start.sh
```

연동할 메일함을 고르고 이전 메일도 가져올지 정하세요. 예상 통수와 Gmail 라벨을 확인한 뒤 **이 설정으로 시작**을 선택하고 Enter를 누르세요.

<img src="docs/images/mailboxes.png" width="560" alt="메일함 선택 화면. 네이버 메일함 5개가 선택돼 있고 안 읽은 메일은 총 24통입니다.">

- **진행 화면만 닫기** — `Ctrl+C`를 눌러도 연동은 계속됩니다. `./scripts/start.sh`로 다시 열 수 있습니다.
- **연동 멈추기** — `S`를 누르고 **연동 종료**를 선택한 뒤 Enter를 누르세요.

## 도움말

네이버에 있는 메일이 Gmail에 오지 않았다면 [한 통씩 복구하는 방법](docs/operations.md#메일-한-통-복구)을 확인하세요.

v0.1.0에서 새 메일이 오지 않나요? 연동 이력과 네이버 휴지통을 지우지 말고 [메일함을 먼저 점검하세요](docs/operations.md#네이버에서-최신-메일을-이동한-뒤-새-메일이-오지-않을-때).

[설치 안내](docs/installation.md) · [메일함·라벨·휴지통 설정](docs/settings.md) · [자주 묻는 질문](docs/faq.md) · [운영과 백업](docs/operations.md) · [변경 내역](CHANGELOG.md)

[설계](docs/design.md) · [검증 결과](docs/verification.md) · [보안 제보](SECURITY.md) · [MIT 라이선스](LICENSE) · [의존성 고지](THIRD_PARTY_NOTICES.txt)
