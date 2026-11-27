# PostNaru

PostNaru는 활성화 이후 네이버에 도착한 메일을 Gmail 받은편지함에 복사하는 Rust 프로그램입니다. Gmail에서 그 메시지를 읽으면 대응하는 네이버 원본에도 읽음을 표시합니다. 자기 컴퓨터의 Docker에서 실행하며 메일을 중계하는 별도 서버는 필요하지 않습니다.

## 클론 후 설정하기

Docker Compose를 사용합니다. 두 메일 계정 모두 IMAP 앱 비밀번호로 연결합니다. 개인 Gmail에는 2단계 인증이 필요하고 네이버 메일에는 IMAP 사용을 허용해야 합니다. [네이버 IMAP 설정](https://help.naver.com/service/30029/contents/21344?lang=ko&osType=COMMONOS) · [네이버 앱 비밀번호](https://help.naver.com/service/5640/contents/8584?lang=ko&osType=COMMONOS) · [Google 앱 비밀번호](https://myaccount.google.com/apppasswords)

1. 새로 클론한 저장소 루트에서 `(umask 077; cp -n .env.example .env)`로 나만 읽고 쓸 수 있는 `.env`를 만듭니다.
2. 편집기로 `.env`를 열고 아래 네 값을 작은따옴표 안에 채웁니다. 두 계정 모두 각각 발급한 **앱 비밀번호**를 사용합니다. Google이 네 글자씩 띄워 보여주면 공백까지 그대로 붙여넣으세요.

```dotenv
NAVER_EMAIL=''
NAVER_APP_PASSWORD=''
GMAIL_EMAIL=''
GMAIL_APP_PASSWORD=''
```

3. 저장소 루트에서 연결을 한 번 확인합니다.

```sh
docker compose run --build --rm bridge check
```

`"read_only_check":"passed"`가 나오면 두 계정에 로그인해 메일함을 조회한 것입니다. `check`는 메일·라벨·읽음 상태를 바꾸지 않고 종료합니다. 외부 연결 없이 입력 형식만 검사하려면 마지막 명령의 `check`를 `check-config`로 바꾸세요. 새 설치에는 Google Cloud 설정이나 별도 입력 프로그램이 필요 없습니다.

`.env`는 로컬에 평문으로 저장하며 Git과 이미지 빌드에서 제외됩니다. Docker 접근 권한이 있는 사용자는 실행 중인 컨테이너의 환경을 조회할 수 있으므로 실제 계정으로 실행한 `docker inspect`나 `docker compose config` 출력을 공유하지 마세요.

실제 두 계정에서 앱 비밀번호로 로그인해 네이버 전용 폴더의 새 시험 메일 2건을 Gmail에 복사했습니다. 한글 본문과 첨부가 일치했고, Gmail에서 읽은 한 건만 네이버에서도 읽음으로 바뀌었습니다. [검증 범위](docs/verification.md) · [제한된 실제 메일 시험](docs/gmail-imap-test.md) · [이전 Google Cloud 프로젝트 정리](docs/operations.md#이전-google-cloud-프로젝트-정리)

## Gmail 라벨 선택하기

네이버 메일은 Gmail 받은편지함에 도착합니다. 기본으로 붙는 `PostNaru` 라벨을 누르면 네이버에서 가져온 메일만 모아 볼 수 있습니다.

| 원하는 동작 | `.env` 설정 |
| --- | --- |
| 기본 라벨 사용 | `GMAIL_LABEL` 항목 생략 |
| 다른 이름 사용 | `GMAIL_LABEL='Naver'` |
| 라벨 없이 받기 | `GMAIL_LABEL=''` |

기본 IMAP 방식의 라벨 이름에는 영문·숫자·하이픈(`-`)·밑줄(`_`)을 사용할 수 있습니다. 개인 TOML을 쓰면 항목 생략 시 그 파일의 `gmail_label`을 따릅니다.

`.env`를 저장하면 다음 `once`부터 새로 가져오는 메일에 적용됩니다. 상시 운영 중인 컨테이너는 재생성해야 새 설정을 읽습니다. 이미 가져온 메일은 기존 라벨을 유지하고, 라벨을 꺼도 Gmail에서 읽으면 네이버 원본에 계속 반영됩니다.

## 처음에 과거 메일도 가져오기

기본값은 최초 활성화 이후의 새 메일부터 받는 것입니다. 기존 메일도 Gmail에서 보고 싶으면 **첫 `activate` 전에** 저장소 루트의 `.env`에 아래 중 한 줄을 넣으세요.

| 원하는 범위 | `.env` 한 줄 |
| --- | --- |
| 새 메일부터 | `INITIAL_IMPORT=''` 또는 항목 생략 |
| 가장 최근에 받은 1통 | `INITIAL_IMPORT='count:1'` |
| 활성화 직전 30일 동안 받은 모든 메일 | `INITIAL_IMPORT='days:30'` |
| 2026년 11월 1일 한국 시간 0시부터 활성화까지 받은 모든 메일 | `INITIAL_IMPORT='since:2026-11-01'` |

통수와 일수에는 원하는 양의 정수를 넣습니다. 기준은 네이버 서버 수신 시각이며 1일은 24시간입니다. 기본 대상은 받은편지함이고 여러 폴더를 지정하면 `count`는 지정 폴더 전체의 합계입니다.

`activate`가 처음 가져올 목록을 저장하고, `once` 또는 `run`이 Gmail에 메일을 추가합니다. 이후 도착한 새 메일도 계속 대상입니다. 같은 볼륨으로 재시작하면 처음 고른 목록에서 이어가며, 이미 활성화한 설치에서 이 값을 바꿔도 과거 범위를 다시 계산하지 않습니다. [활성화와 실행 방법](docs/operations.md#활성화와-제한-시험)

## 어떤 메일이 바뀌나요?

- 최초 활성화 시 네이버 폴더별 시작점을 저장합니다. 이전 메일은 `INITIAL_IMPORT`로 고른 범위만 가져옵니다. 다른 폴더로 자동 분류된 메일은 그 폴더를 지정해야 처리합니다.
- 새 메일은 Gmail 받은편지함에 원래 읽음 상태로 추가하고 설정한 라벨을 붙입니다. 원본 MIME 앞에 복구용 `X-PostNaru-Operation` 헤더 한 줄을 추가합니다.
- **복사한 개별 메시지**가 Gmail에서 안 읽음에서 읽음으로 바뀐 것을 관측했을 때만 네이버 원본에 읽음을 추가합니다. Gmail의 필터·다른 클라이언트가 만든 변경도 포함하며, 폴링 사이의 변화는 놓칠 수 있습니다.
- 안 읽음 되돌리기, 별표, 이동, 삭제는 상대 계정에 전파하지 않습니다. Gmail에서 보관·삭제한 복사본을 다시 만들지 않습니다. 기존 Gmail 가져오기나 자동 전달과 수집 구간이 겹치면 중복될 수 있습니다.
- 복사 결과나 네이버 UID의 정체가 불확실하면 해당 작업을 보류합니다. SQLite 상태 디렉터리에는 대응 이력과 수신 기준점이 있으므로 보존하세요. 오래된 백업으로 재개하면 중복될 수 있습니다.

[설계와 한계](docs/design.md) · [검증 범위](docs/verification.md) · [백업·복원·장애 대응](docs/operations.md) · [보안 제보](SECURITY.md)

PostNaru 소스는 [MIT 라이선스](LICENSE)로 제공합니다. 의존성에는 [각 패키지의 라이선스와 고지](THIRD_PARTY_NOTICES.txt)가 적용됩니다.
