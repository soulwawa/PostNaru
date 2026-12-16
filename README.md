# PostNaru

PostNaru는 네이버 메일을 **Gmail 받은편지함**으로 가져옵니다. Gmail에서 읽으면 네이버에서도 읽음으로 표시됩니다. 기본 설정에서는 새 메일만 가져오며, Gmail에서 휴지통으로 옮겨도 네이버 원본은 그대로 둡니다.

Apple Silicon Mac 또는 Linux arm64에서 Docker가 실행되는 동안 연동됩니다. [설치 조건](docs/installation.md#실행-환경) · [기존 설치 업데이트](docs/operations.md#백업-복원-업데이트)

## AI에게 설치 맡기기

터미널을 사용할 수 있는 AI에게 아래 문장을 보내세요. [AI용 설치 지침](docs/ai-setup.md)

```text
https://github.com/soulwawa/PostNaru 설치를 준비해 줘.
이미 클론했다면 기존 폴더를 쓰고, 없으면 클론해 줘.
docs/ai-setup.md를 따라 기존 설정과 연동 이력을 보존해 줘.
두 계정의 주소와 앱 비밀번호는 내가 .env에 입력할게.
저장했다고 하면 연결만 확인하고 멈춰 줘. 연동은 내가 직접 시작할게.
```

## 직접 설치하기

처음 설치한다면 [네이버 IMAP을 켜고 두 계정의 앱 비밀번호를 발급](docs/installation.md#앱-비밀번호-준비)한 뒤 터미널에서 실행하세요.

```sh
git clone https://github.com/soulwawa/PostNaru.git &&
  cd PostNaru &&
  ./scripts/check-platform.sh &&
  (umask 077 && cp -n .env.example .env)
```

편집기로 [`.env`에 두 계정의 주소와 앱 비밀번호](docs/installation.md#계정-입력)를 입력하세요. **비밀번호는 AI 채팅에 보내지 마세요.**

## 연동 시작

AI가 연결을 확인했거나 직접 `.env`를 저장했다면, 터미널에서 `PostNaru` 폴더를 열고 실행하세요.

```sh
./scripts/start.sh
```

메일함과 가져올 범위를 고르세요. 과거 메일도 선택할 수 있습니다. 예상 통수와 Gmail 라벨을 확인한 뒤 **이 설정으로 시작**을 선택하고 Enter를 누르세요.

<img src="docs/images/mailboxes.png" width="560" alt="메일함 다섯 개에서 안 읽은 메일 24통을 확인하고 방향키로 연동할 메일함을 선택하는 예시">

`Ctrl+C`로 진행 화면을 닫아도 연동은 계속됩니다. 같은 명령으로 다시 열 수 있습니다. 연동을 멈추려면 `S`를 누르고 **연동 종료**를 선택하세요.

## 도움말

v0.1.0에서 새 메일이 오지 않으면 이력을 지우지 말고 [메일함 점검 방법](docs/operations.md#네이버에서-최신-메일을-이동한-뒤-새-메일이-오지-않을-때)을 확인하세요.

[설치 안내](docs/installation.md) · [메일함·라벨·휴지통 설정](docs/settings.md) · [자주 묻는 질문](docs/faq.md) · [운영과 백업](docs/operations.md) · [변경 내역](CHANGELOG.md)

[설계](docs/design.md) · [검증 결과](docs/verification.md) · [보안 제보](SECURITY.md) · [MIT 라이선스](LICENSE) · [의존성 고지](THIRD_PARTY_NOTICES.txt)
