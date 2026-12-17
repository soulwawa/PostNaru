# 처음 설치하기

[PostNaru](../README.md) · [AI에게 맡기기](ai-setup.md) · [이미 설치한 경우](operations.md#백업-복원-업데이트)

## 실행 환경

Apple Silicon Mac이나 Linux arm64에 Git과 Docker를 설치하고 Docker를 실행하세요. Intel Mac과 x86 PC는 지원하지 않습니다. [Mac용 Docker](https://docs.docker.com/desktop/setup/install/mac-install/) · [Linux용 Docker](https://docs.docker.com/engine/install/)

터미널에서 다음 명령을 실행하세요. 첫 번째 명령의 결과가 `linux/arm64` 또는 `linux/aarch64`인지, 나머지 두 명령에 버전이 표시되는지 확인하세요.

```sh
docker info --format '{{.OSType}}/{{.Architecture}}'
docker compose version
docker buildx version
```

연동 중에는 컨테이너가 CPU 1코어와 메모리 512MiB까지 사용합니다. Docker Desktop을 실행하거나 처음 이미지를 빌드할 때는 자원이 더 필요합니다.

## 앱 비밀번호 준비

네이버와 Google에서 각각 2단계 인증을 켜고 **PostNaru 전용 앱 비밀번호**를 만드세요. Google Cloud 프로젝트는 필요 없습니다.

1. **네이버**에서 [앱 비밀번호를 발급받으세요](https://help.naver.com/service/5640/contents/8584?lang=ko&osType=COMMONOS). PC 네이버 메일의 **환경설정 → POP3/IMAP 설정 → IMAP/SMTP 설정**에서 **사용함**을 선택하세요. [IMAP 설정 안내](https://help.naver.com/service/30029/contents/21344?lang=ko&osType=COMMONOS)
2. **Google**의 [앱 비밀번호 페이지](https://myaccount.google.com/apppasswords)에서 비밀번호를 만드세요. 네 글자씩 띄어 쓴 16자리를 그대로 붙여넣어도 됩니다. 회사나 학교 계정에서 메뉴가 보이지 않으면 [발급 조건](https://support.google.com/accounts/answer/185833?hl=ko)을 확인하세요.

## 설치 폴더 준비

AI가 파일을 준비했거나 README의 설치 명령을 실행했다면 [계정 입력](#계정-입력)으로 넘어가세요.

처음 설치한다면 아래 명령을 실행하세요. 이미 클론했다면 기존 `PostNaru` 폴더로 이동하세요.

```sh
git clone https://github.com/soulwawa/PostNaru.git && cd PostNaru
```

이제 실행 환경을 확인하고 `.env`를 만드세요. 새 파일은 본인만 읽고 쓸 수 있습니다. 이미 있는 파일은 덮어쓰지 않습니다.

```sh
./scripts/check-platform.sh && (test -e .env || (umask 077 && cp -n .env.example .env))
```

같은 Docker에서 실행하면 설치 폴더가 달라도 기본적으로 연동 이력(`postnaru_state`)을 공유합니다. 이미 사용 중이라면 [백업 후 업데이트](operations.md#백업-복원-업데이트)하세요.

## 계정 입력

설치 폴더에서 `.env`를 편집기로 여세요. Mac의 Finder에서 파일이 보이지 않으면 `⌘ + Shift + .`을 누르세요.

각 줄의 작은따옴표 사이에 이메일 주소와 앱 비밀번호를 입력하고 저장하세요.

```dotenv
NAVER_EMAIL=''
NAVER_APP_PASSWORD=''
GMAIL_EMAIL=''
GMAIL_APP_PASSWORD=''
```

**`.env`에는 비밀번호가 그대로 저장됩니다.** Git과 Docker 이미지에는 이 파일이 포함되지 않지만 Docker에 접근할 수 있는 사람은 컨테이너의 환경 변수를 볼 수 있습니다. `.env`나 `docker inspect`, `docker compose config`의 전체 출력을 공유하지 마세요.

- **AI에게 맡겼다면** “저장했어”라고만 알려 주세요. AI는 두 계정의 연결을 확인한 뒤 멈춥니다.
- **직접 설치했다면** 바로 다음 단계로 가세요. 시작할 때 두 계정을 확인합니다. [연결만 먼저 검사하기](operations.md#계정-설정과-연결-검사)

## 처음 시작하기

터미널에서 설치 폴더로 이동한 뒤 아래 명령을 실행하세요. 화면에서 방향키와 Enter로 선택할 수 있습니다.

```sh
./scripts/start.sh
```

1. **메일함 선택** — Gmail에서 보고 싶은 네이버 메일함을 고르세요.
2. **가져올 범위** — 새 메일만 받을지, 이전 메일도 가져올지 정하세요.
3. **시작 확인** — 예상 통수와 설정을 살펴보세요. 처음에는 **취소**가 선택되어 있습니다. `→`로 **이 설정으로 시작**을 고르고 Enter를 누르세요.

기본 설정에서는 연동을 시작한 뒤에 받은 메일만 가져옵니다. Gmail에서 `PostNaru` 라벨을 누르면 모아 볼 수 있습니다. 새 메일이 없을 때는 **대기 중**이 표시됩니다.

[가져올 범위와 라벨 선택](settings.md) · [로그인이 안 될 때](faq.md#로그인이-거부되면-어떻게-하나요) · [진행 확인과 중지](operations.md#실행-관측-중지)
