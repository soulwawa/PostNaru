# Gmail IMAP와 앱 비밀번호

네이버와 Gmail에 IMAP으로 직접 연결합니다. Google Cloud 프로젝트나 OAuth JSON을 발급하는 단계는 없습니다. **현재 Gmail IMAP 복사·읽음 처리는 모의 서버에서만 검증했습니다.**

## 처음 연결할 때

1. 네이버에서 IMAP을 허용하고 네이버 앱 비밀번호를 준비합니다. 개인 Gmail에서 2단계 인증을 켜고 [앱 비밀번호](https://myaccount.google.com/apppasswords)를 하나 발급합니다.
2. 클론한 저장소의 루트에서 아래 첫 명령을 실행합니다. 새 설치에서는 양쪽 메일 주소와 앱 비밀번호를 차례로 입력합니다. 도구가 폴더를 만들며 비밀번호는 터미널에 표시되지 않습니다. 기존 `config.toml`의 주소와 이미 저장한 비밀번호는 다시 묻지 않습니다.
3. 나머지 두 명령으로 설정 형식과 연결을 확인합니다.

```sh
python3 scripts/prepare-imap-test.py
docker compose -f compose.imap-test.yaml run --build --rm imap-test check-config
docker compose -f compose.imap-test.yaml run --rm imap-test check
```

Python 3.11 이상이 필요합니다. 계정 없이 설정만 살펴보려면 첫 명령에 `--prepare-only`를 붙이고 `check-config`까지만 실행하세요. 새 설치에서 자동 생성한 `config.imap-test.toml`에 예시 주소가 있다면, 연결 전 실제 주소로 바꾸고 준비 도구를 다시 실행해 비밀번호를 입력합니다.

`check`는 네이버 대상 폴더와 Gmail 확장 기능·전체보관함·스팸·휴지통·INBOX를 조회합니다. 접속 기록은 남을 수 있지만 메일·라벨·플래그·기준 DB는 쓰지 않습니다. Compose의 기본 명령도 `check`입니다. `gmail-imap-special-folders-missing`이면 특수 폴더가 IMAP에 노출되는지 확인하세요. `authentication`이면 계정, 앱 비밀번호, 조직 정책을 확인하세요.

| 로컬 파일 | 용도 |
| --- | --- |
| `config.imap-test.toml` | 계정 주소, 허용 폴더, 시험마다 구별할 Gmail 라벨 이름 |
| `secrets/naver-password`, `secrets/gmail-app-password` | 각 계정의 앱 비밀번호. 생성 시 파일 권한 0600 |
| `state-canary/gmail-imap/` | 시험 전용 상태. 설정·연결 검사만 하면 비어 있음 |

**Gmail API와 IMAP은 별도 상태를 사용합니다.** 기존 DB를 복사하거나 전송 방식만 바꿔 기존 이력으로 재개하지 마세요.

## 나중에 새 메일 최대 3건으로 직접 시험하기

아래 명령은 연결 검사와 달리 실제 메일을 바꿉니다. 다른 프로세스가 같은 계정을 동기화하지 않는 상태에서, 새 시험 메일만 들어오는 **빈 네이버 전용 폴더**, 사용하지 않은 Gmail 라벨 이름, 비어 있는 시험 상태 디렉터리를 준비하세요. 이전 시험의 상태가 있다면 보존하고 별도 시험 공간을 사용합니다.

1. `config.imap-test.toml`의 `folders`를 전용 폴더 하나로 지정합니다(예: `["PostNaruTest"]`). Gmail에 같은 이름의 시험 라벨이 없는지 확인합니다. `check`를 다시 실행한 뒤 `docker compose -f compose.imap-test.yaml run --rm imap-test activate`로 이 폴더의 시작점을 저장합니다.
2. 기준 설정 다음 초부터, 처음에 안 읽음인 새 시험 메일을 최대 3건 전용 폴더에 넣습니다. 한글 본문과 작은 첨부를 포함하면 원문도 대조할 수 있습니다. 기존 메일은 옮기지 마세요.
3. `docker compose -f compose.imap-test.yaml run --rm imap-test once --max-copies 3`을 실행합니다. Gmail에서 시험 라벨의 메시지 수와 첨부를 확인합니다. 본문을 열면 Gmail에 읽음으로 기록될 수 있으므로 대조할 메시지를 먼저 정합니다.
4. Gmail에서 그중 한 건만 읽고 같은 `once`를 다시 실행합니다. 네이버에서는 그 메시지만 읽음으로 바뀌어야 합니다. 다시 실행했을 때 추가 복사·읽음 쓰기가 없는지 확인합니다. 종료 후 양쪽의 시험 메시지와 Gmail 시험 라벨만 직접 정리합니다. 라벨만 삭제하면 Gmail에는 메시지가 남습니다.

`--max-copies 3`은 복사 **건수**를 제한합니다. 실제 INBOX에서 시험 메일만 고르는 기능은 없습니다. 실제 INBOX의 `UIDVALIDITY=0`을 시험하려면 [허용 목록을 검사하는 시험 코드](../tests/inbox_canary.rs)에 새 UID·원문 해시·서버 수신 시각을 지정하는 별도 절차가 필요합니다. 시험 DB를 운영용으로 전환하지 마세요.

## IMAP에서 확인할 한계

- 앱 비밀번호는 Gmail API처럼 작업별 권한을 좁힐 수 없습니다. 2단계 인증이 필요하며, 일부 조직 계정과 고급 보호 계정에서 발급이 제한됩니다. Google 계정 비밀번호를 바꾸면 앱 비밀번호도 취소됩니다. [Google 안내](https://support.google.com/accounts/answer/185833?hl=ko)
- 시험 라벨에는 영문·숫자·`-`·`_`를 사용할 수 있습니다. IMAP 특수 폴더는 이름 대신 `LIST` 속성으로 식별합니다.
- 메시지 추가와 라벨 부착은 별도 명령입니다. 새 UID 범위에서 작업 표식과 원문이 일치하는 복사본에만 라벨을 붙입니다. 추가만 성공하면 `copy-label-unverified`로 보류할 수 있습니다. 응답 유실 뒤 자동 재복사는 하지 않습니다.
- Gmail ID로 읽음 상태를 조회합니다. 폴더 이동 중 일시적으로 조회되지 않으면 추적이 종료될 수 있습니다. 대량 메일 처리 시간, Gmail의 실제 원문 보존·중복 처리, 장기 운영은 검증 전입니다. [Gmail IMAP 확장](https://developers.google.com/workspace/gmail/imap/imap-extensions)
