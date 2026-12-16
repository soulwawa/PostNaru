# 처음 설치하기

[PostNaru](../README.md) · [AI에게 맡기기](ai-setup.md) · [이미 설치한 경우](operations.md#백업-복원-업데이트)

## 실행 환경

Apple Silicon Mac이나 Linux arm64에 Git과 Docker를 설치하고 Docker를 실행하세요. Intel Mac과 x86 PC는 지원하지 않습니다. [Mac용 Docker](https://docs.docker.com/desktop/setup/install/mac-install/) · [Linux용 Docker](https://docs.docker.com/engine/install/)

터미널에서 아래 세 명령이 모두 실행되는지 확인하세요. 첫 줄의 결과가 `linux/arm64` 또는 `linux/aarch64`여야 합니다.

```sh
docker info --format '{{.OSType}}/{{.Architecture}}'
docker compose version
docker buildx version
```

상시 연동 컨테이너는 CPU를 최대 1코어, 메모리를 최대 512MiB 사용합니다. Docker Desktop 자체와 첫 이미지 빌드에는 별도 자원이 필요합니다.

## 앱 비밀번호 준비

두 계정 모두 2단계 인증을 켜고 **PostNaru 전용 앱 비밀번호**를 발급하세요. 기본 설치에는 Google Cloud 프로젝트가 필요 없습니다.

- **네이버** — [앱 비밀번호 발급 안내](https://help.naver.com/service/5640/contents/8584?lang=ko&osType=COMMONOS)를 따르세요. PC 네이버 메일의 **환경설정 → POP3/IMAP 설정 → IMAP/SMTP 설정**에서 **사용함**을 선택하세요. [IMAP 설정 안내](https://help.naver.com/service/30029/contents/21344?lang=ko&osType=COMMONOS)
- **Google** — [앱 비밀번호 발급](https://myaccount.google.com/apppasswords)에서 생성하세요. 16자리를 네 글자씩 띄운 그대로 붙여넣어도 됩니다. 회사나 학교 계정에서는 메뉴가 보이지 않을 수 있습니다. [발급 조건 확인](https://support.google.com/accounts/answer/185833?hl=ko)

## 설치 폴더 준비

AI가 파일을 준비했거나 README의 설치 명령을 실행했다면 [계정 입력](#계정-입력)으로 넘어가세요.

처음 설치할 때만 아래 명령을 실행하세요. 이미 클론했다면 터미널에서 기존 `PostNaru` 폴더로 이동하세요.

```sh
git clone https://github.com/soulwawa/PostNaru.git && cd PostNaru
```

다음 명령으로 실행 환경을 확인하고 `.env`를 준비하세요. 새 파일은 본인만 읽고 쓸 수 있습니다. 기존 파일은 그대로 둡니다.

```sh
./scripts/check-platform.sh && (test -e .env || (umask 077 && cp -n .env.example .env))
```

같은 Docker 엔진에서는 폴더를 바꿔도 기본 연동 이력(`postnaru_state`)을 공유합니다. 기존 서비스가 있으면 [백업 및 업데이트 절차](operations.md#백업-복원-업데이트)를 따르세요.

## 계정 입력

설치 폴더의 `.env`를 편집기로 열고 아래 네 항목의 작은따옴표 안에 입력하세요. macOS Finder에서 파일이 보이지 않으면 `⌘ + Shift + .`을 누르세요.

```dotenv
NAVER_EMAIL=''
NAVER_APP_PASSWORD=''
GMAIL_EMAIL=''
GMAIL_APP_PASSWORD=''
```

`.env`에는 비밀번호가 평문으로 저장됩니다. 파일은 Git과 이미지 빌드에서 제외되지만 Docker에 접근할 수 있는 사용자는 컨테이너 환경을 볼 수 있습니다. 파일 내용, `docker inspect`나 `docker compose config`의 전체 출력을 공유하지 마세요.

AI에게 맡겼다면 **저장했어**라고만 알려 주세요. AI가 설정과 두 계정의 연결을 확인한 뒤 멈춥니다. 직접 설치할 때는 시작 화면에서도 두 계정을 확인하므로 별도 검사는 선택 사항입니다. [시작 전에 연결만 검사하기](operations.md#계정-설정과-연결-검사)

## 처음 시작하기

방향키와 Enter를 쓸 수 있는 터미널에서 설치 폴더로 이동해 실행하세요.

```sh
./scripts/start.sh
```

1. **메일함 선택**에서 연동할 네이버 메일함을 고릅니다.
2. **가져올 범위**에서 새 메일부터 받을지, 과거 메일도 가져올지 고릅니다.
3. **시작 확인**에서 예상 통수와 설정을 확인합니다. 처음 커서는 **취소**에 있습니다. `→`로 **이 설정으로 시작**을 선택하고 Enter를 누르세요.

기본 설정으로 시작하면 그때부터 도착하는 메일이 Gmail 받은편지함에 `PostNaru` 라벨과 함께 표시됩니다. 새 메일이 없으면 **대기 중**으로 표시되는 것이 정상입니다.

[가져올 범위와 라벨 선택](settings.md) · [로그인이 안 될 때](faq.md#로그인이-거부되면-어떻게-하나요) · [진행 확인과 중지](operations.md#실행-관측-중지)
