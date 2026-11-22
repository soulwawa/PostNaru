# PostNaru

PostNaru는 활성화 이후 네이버에 도착한 메일을 Gmail 받은편지함에 복사하는 Rust 프로그램입니다. Gmail에서 그 메시지를 읽으면 대응하는 네이버 원본에도 읽음을 표시합니다. 자기 컴퓨터의 Docker에서 실행하며 메일을 중계하는 별도 서버는 필요하지 않습니다.

| Gmail 연결 방식 | 준비할 것 | 확인한 범위 |
| --- | --- | --- |
| **IMAP · 앱 비밀번호** | 개인 Gmail의 2단계 인증과 앱 비밀번호 | 로컬 모의 서버 시험 통과. 실계정 복사·읽음 반영은 아직 검증 전 |
| Gmail API · OAuth | 자신의 Google Cloud 프로젝트와 Desktop OAuth 클라이언트 | 실제 네이버 INBOX의 새 합성 메일 3건으로 복사·읽음 반영 확인 |

## 클론 후 Gmail 앱 비밀번호로 연결하기

Apple Silicon Mac의 Docker Desktop(Linux arm64 컨테이너), Docker Compose, Python 3.11 이상을 사용합니다. Rust는 Docker 안에서 빌드합니다.

1. 네이버 메일에서 IMAP을 허용하고 네이버 계정의 앱 비밀번호를 만듭니다. [네이버 설정 안내](https://help.naver.com/service/30029/contents/21344?lang=ko&osType=COMMONOS)
2. Google 계정에서 2단계 인증을 켜고 PostNaru용 16자리 앱 비밀번호를 하나 만듭니다. 일부 회사·학교 계정과 고급 보호 계정에서는 발급이 제한됩니다. [앱 비밀번호 발급](https://myaccount.google.com/apppasswords) · [Google 안내](https://support.google.com/accounts/answer/185833?hl=ko)
3. Mac의 Finder에서 저장소의 `scripts/prepare-imap-test.command`를 더블클릭합니다. 터미널을 사용한다면 저장소 루트에서 `python3 scripts/prepare-imap-test.py`를 실행해도 됩니다. 이미 저장한 계정 주소와 앱 비밀번호는 다시 묻지 않습니다.
4. Google 앱 비밀번호가 `abcd efgh ijkl mnop`처럼 보이면 **공백까지 그대로 붙여넣고 Enter를 누르세요.** 입력 중에는 글자가 보이지 않습니다. 도구가 묶음 사이 공백을 제거하고 16자리를 확인합니다.

준비 도구가 `secrets/`를 만들고 네이버 비밀번호는 `secrets/naver-password`, Gmail 비밀번호는 `secrets/gmail-app-password`에 저장합니다. 두 파일 모두 현재 사용자만 읽고 쓸 수 있습니다. `.env`에는 Docker 실행용 사용자·그룹 번호만 설정합니다.

설정 후 저장소 루트에서 양쪽 연결을 한 번 확인합니다.

```sh
docker compose -f compose.imap-test.yaml run --build --rm imap-test check
```

`check` 결과에 `"read_only_check":"passed"`가 표시되면 양쪽 연결에 성공한 것입니다. 이 명령은 메일·라벨·읽음 상태를 바꾸거나 동기화를 시작하지 않습니다.

실계정 없이 빌드·시험하려면 [기여 및 자동 시험](CONTRIBUTING.md)을, 실제 복사를 시험할 때는 [별도 메일함을 사용하는 절차](docs/gmail-imap-test.md)를 따르세요. Gmail API를 사용하려면 [OAuth 설정과 운영](docs/operations.md)을 참고하세요.

## 어떤 메일이 바뀌나요?

- 최초 활성화 시 네이버 폴더별 시작점을 저장합니다. 그때 이미 있던 메일은 가져오지 않습니다. 기본 대상은 `INBOX`이며, 다른 폴더로 자동 분류된 메일은 그 폴더를 추가해야 처리합니다.
- 새 메일은 Gmail 받은편지함과 전용 라벨에 넣고 원래 읽음 상태를 보존합니다. 원본 MIME 앞에 복구용 `X-PostNaru-Operation` 헤더 한 줄을 추가합니다.
- **복사한 개별 메시지**가 Gmail에서 안 읽음에서 읽음으로 바뀐 것을 관측했을 때만 네이버 원본에 읽음을 추가합니다. Gmail의 필터·다른 클라이언트가 만든 변경도 포함하며, 폴링 사이의 변화는 놓칠 수 있습니다.
- 안 읽음 되돌리기, 별표, 이동, 삭제는 상대 계정에 전파하지 않습니다. Gmail에서 보관·삭제한 복사본을 다시 만들지 않습니다. 기존 Gmail 가져오기나 자동 전달과 수집 구간이 겹치면 중복될 수 있습니다.
- 복사 결과나 네이버 UID의 정체가 불확실하면 해당 작업을 보류합니다. SQLite 상태 디렉터리에는 대응 이력과 수신 기준점이 있으므로 보존하세요. 오래된 백업으로 재개하면 중복될 수 있습니다.

[설계와 한계](docs/design.md) · [검증 범위](docs/verification.md) · [백업·복원·장애 대응](docs/operations.md) · [보안 제보](SECURITY.md)

PostNaru 소스는 [MIT 라이선스](LICENSE)로 제공합니다. 의존성에는 [각 패키지의 라이선스와 고지](THIRD_PARTY_NOTICES.txt)가 적용됩니다.
