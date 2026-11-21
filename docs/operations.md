# Gmail API 설정과 운영

이 절차는 자신의 Google Desktop OAuth 클라이언트를 쓰는 경우에 사용합니다. 개인 Gmail 앱 비밀번호로 먼저 연결하려면 [IMAP 연결과 제한 시험](gmail-imap-test.md)을 참고하세요. 두 방식은 상태 디렉터리를 따로 사용합니다.

## 1. 로컬 준비

프로젝트 루트에서 실행합니다. 호스트에서 별도 동기화 데몬을 설치하지 않습니다.

```sh
umask 077
mkdir -p secrets state backups
chmod 700 secrets state backups
cp -n config.example.toml config.toml
# 기존 .env가 있으면 덮어쓰지 않고 해당 UID/GID를 확인합니다.
test -e .env || printf 'POSTNARU_UID=%s\nPOSTNARU_GID=%s\n' "$(id -u)" "$(id -g)" > .env
docker build --target runtime -t postnaru:local .
```

- [ ] `config.toml`에 계정 주소와 라벨을 설정합니다. 비밀번호/토큰 필드는 없습니다.
- [ ] 런타임 UID/GID를 호스트 사용자와 맞춰 0600 비밀 파일과 0700 상태 디렉터리를 읽도록 합니다. Compose는 `./state`를 `/state`에 영속 bind mount합니다.
- [ ] `secrets`, `state`, `.env`, `config.toml`, `backups`는 Git 제외 대상입니다. 소스 공개 전에도 실제 포함 파일을 확인합니다.
- [ ] 기존 Gmail 가져오기/전달의 활성 여부와 중첩 기간을 사용자가 확인합니다. 프로그램이 설정을 바꾸거나 유사 메일을 삭제하지 않습니다.

## 2. 네이버와 Google 인증

### 네이버

- [ ] 본인이 사용할 계정에서 IMAP 사용, 2단계 인증, 애플리케이션 비밀번호를 준비합니다. [공식 안내](https://help.naver.com/service/30029/contents/21344?lang=ko&osType=COMMONOS)를 따릅니다.
- [ ] 로컬 편집기로 `secrets/naver-password` 파일을 만들고 비밀번호 한 줄만 저장합니다. `chmod 600 secrets/naver-password`를 적용합니다. 비밀번호를 채팅, 셸 명령 인자, 환경변수, Git에 넣지 않습니다.
- [ ] `imap.naver.com:993`의 인증서/호스트 검증을 그대로 사용합니다. 인증 오류를 해결하려고 TLS 검증을 해제할 옵션은 없습니다.

### Gmail Desktop OAuth

- [ ] 본인 Google Cloud 프로젝트에서 Gmail API와 OAuth 동의 화면을 설정하고 **Desktop app** 클라이언트 JSON을 `secrets/google-client.json`에 저장합니다. 유료 서비스나 결제 활성화는 이 절차에 포함하지 않습니다.
- [ ] `chmod 600 secrets/google-client.json`을 적용합니다.
- [ ] 아래 일회성 인증 도구를 실행하고 출력된 Google URL을 본인 브라우저에서 엽니다. 이 도구는 메일을 추가하거나 라벨을 만들지 않습니다. 호스트 포트는 반드시 `127.0.0.1`에만 노출합니다.

```sh
docker run --rm -it --read-only --cap-drop ALL --security-opt no-new-privileges \
  --user "$(id -u):$(id -g)" \
  -p 127.0.0.1:8765:8765 -v "$PWD/secrets:/run/secrets" \
  postnaru:local authorize \
  --client-file /run/secrets/google-client.json --output /run/secrets/gmail-oauth.json
```

8765 포트를 다른 서비스가 사용 중이면 그 서비스를 중지하지 말고 빈 포트를 선택합니다. 예를 들어 `-p 127.0.0.1:8766:8766`과 `authorize --port 8766`을 함께 지정합니다. 호스트·컨테이너·인증 옵션의 포트 번호가 같아야 합니다.

PKCE + state를 검증하고 갱신 토큰을 0600 파일로 저장합니다. 출력 경로가 이미 있으면 덮어쓰지 않습니다. 재인증은 새 파일 이름으로 생성해 성공을 확인하고, 서비스를 중지한 상태에서 원자적으로 교체합니다. 인증 코드/토큰을 대화에 붙이지 않습니다. 토큰은 런타임 메모리에서 갱신하며 refresh token 파일은 읽기 전용입니다.

요청 범위는 `gmail.insert` + `gmail.readonly` + `gmail.labels`입니다. 각각 insert, profile/list/get(raw), label 생성에 사용됩니다. 다른 계정으로 승인하면 profile 주소 검사에서 중지합니다. Google의 외부 앱 **Testing** 상태에서는 이 범위의 refresh token이 7일 뒤 만료될 수 있으므로 운영 전 동의 화면 상태와 정책을 확인해야 합니다. 공개 앱 검증·조직 정책의 적용 여부는 실제 계정 준비 시 확인합니다. [Google 공식 토큰 정책](https://developers.google.com/identity/protocols/oauth2#expiration)

## 3. 쓰기 없는 점검과 활성화

```sh
docker compose run --rm bridge check-config
docker compose run --rm bridge check
```

`check-config`는 일반 설정만 읽습니다. `check`는 인증/프로필과 `EXAMINE`만 사용하고 DB·메일·플래그·라벨을 만들지 않습니다. OAuth access token 발급과 서버 접속 기록은 생길 수 있습니다. 읽기 검사 통과는 원격 쓰기 권한이나 Gmail MIME 보존의 실증이 아닙니다.

`check` 결과의 `zero_uidvalidity_folders`는 UIDVALIDITY 0을 반환한 메일함 수입니다. 0은 허용하되, 실행 시 UIDNEXT 관측 최댓값과 각 메시지의 원문·서버 수신 시각을 검증합니다. 서버가 이 값들을 모두 그대로 재사용하면 재생성을 완전히 구별할 수 없으므로, 네이버 메일함을 복원·재삽입한 뒤에는 기존 상태로 자동 재개하지 않습니다.

새 시험 메일만 들어오는 전용 폴더와 빈 시험 상태를 준비한 경우에만 다음 예제를 실행합니다. `config.toml`의 `folders`가 그 폴더 하나만 지정하는지 먼저 확인하세요.

```sh
docker compose run --rm bridge activate
# 기준 설정 후 도착한 승인 대상만 시험 폴더에 존재하는지 확인한 다음 실행
docker compose run --rm bridge once --max-copies 3
docker compose run --rm bridge status
```

`activate`는 각 폴더 EXAMINE 응답의 UIDNEXT를 기준으로 DB에 저장합니다. 그 응답 뒤 저장 중 도착한 UID도 처리 대상입니다. 응답 전 존재한 UID는 과거 메일입니다. 계정 전체를 동시에 고정한 시각은 아니며 메일함별 경계입니다. 경계 시각과 같은 초이거나 이전 INTERNALDATE는 보류합니다. DB 저장까지 실패했다면 자동 활성화 재개/초기화하지 않습니다. 불완전 상태를 보존하고 원인을 확인해야 합니다.

`once`는 복사 시도 상한만 줄입니다. 이미 관리하는 메시지의 읽음 관측/반영은 계속하므로, 좁은 시험에는 전용 네이버 폴더와 별도 상태를 사용합니다. `once`에서 보류나 오류가 남으면 종료 코드 1이지만 독립적인 작업은 완료됐을 수 있습니다.

실제 INBOX 시험에 일반 `once --max-copies 3`을 쓰면 동시에 도착한 일반 메일까지 대상이 될 수 있습니다. 실제 INBOX에서 시험 메일만 허용하려면 별도 상태와 `tests/inbox_canary.rs`의 허용 목록 기반 시험을 사용합니다. 준비된 최대 3개 UID·원문 해시·수신 시각만 통과시키고 일반 실행과 같은 동기화 엔진을 호출합니다. 시험 목록의 지문도 DB에 고정합니다. **이 INBOX 시험 상태는 일반 `once`/`run`에 사용하거나 운영 상태로 승격하지 않습니다.** 다른 신규 UID를 의도적으로 제외한 시험 전용 이력입니다.

새 폴더는 설정 허용 목록에 **ASCII IMAP wire name**을 추가하고 다음 명령으로 그 시점의 경계를 별도로 저장합니다. Unicode 폴더 자동 인코딩/자동 발견은 MVP에 없습니다. 기존 폴더를 설정에서 제거하면 해당 폴더의 수집과 읽음 처리를 멈추지만 기록은 보존합니다.

```sh
docker compose run --rm bridge add-folder ApprovedFolder
```

## 4. 실행, 관측, 중지

위 연결 검사와 제한 시험을 마치고 본인이 상시 동기화를 시작할 때 실행합니다.

```sh
docker compose --profile live up -d
docker compose logs --tail 50 bridge
docker compose run --rm bridge status
docker compose exec bridge postnaru health --liveness
docker compose exec bridge postnaru health
docker compose stop bridge
docker compose restart bridge
```

`status.running`/`health --liveness`는 OS 잠금 소유를 확인합니다. `last_success`는 오류/보류가 없는 최근 주기이고 `last_cycle`과 구분됩니다. `health`는 잠금, 최근 성공 시각, 마지막 오류를 함께 검사합니다. 보류가 있으면 다른 메일이 처리돼도 readiness가 나빠질 수 있습니다. Docker healthcheck의 실패는 자동 재시작 기능이 아닙니다. `last_*` 값은 Unix 초이고 `copies`, `events`, `issues`, `blocked_folders`는 처리 상태를 나타냅니다. 정상 대기열이 남아 있을 수 있으므로 `last_success`를 전체 대기열 소진으로 해석하지 않습니다.

잠금은 같은 상태 디렉터리를 공유하는 실행을 막습니다. 계정 쌍마다 하나의 운영 상태를 사용하며, DB 복제본을 다른 경로에 두고 동시에 실행하지 않습니다. 전용 시험 상태는 운영 전 별도로 종료합니다.

기본 자동 재시작은 `no`입니다. 호스트가 재시작된 뒤에도 계속 실행하려면 다음 override를 사용합니다.

```sh
docker compose -f compose.yaml -f compose.autostart.yaml --profile live up -d
```

SIGTERM/SIGINT는 현재 대기를 취소하고 종료합니다. 진행 중 원격 쓰기는 다음 실행에서 불확실 상태로 복구합니다. `stop_grace_period`는 20초입니다. 인증/권한/용량 오류는 최대 1시간 간격, 기타 재시도는 30초부터 지수 백오프하며 상태를 DB에 남깁니다. 글로벌 연결 실패도 백오프합니다. 성공 주기 간 대기는 설정된 폴링 주기입니다. 읽음 지연은 대기 시간에 처리·통신 시간과 재시도를 더한 값이며 실시간을 보장하지 않습니다.

## 5. 백업, 복원, 업데이트, 제거

백업은 서비스를 중지한 상태에서만 수행합니다. 잠금이 있으면 실패합니다. DB와 identity가 한 쌍이며 비밀 파일은 별도로 안전하게 보관합니다.

```sh
docker compose stop bridge
docker compose run --rm -v "$PWD/backups:/backups" bridge backup --output /backups/backup-YYYYMMDD-HHMM
```

- [ ] backup 출력은 새 경로여야 합니다. SQLite backup API로 WAL을 포함한 일관된 DB를 생성합니다.
- [ ] 백업 디렉터리·인증정보를 암호화된 디스크/백업 매체에 보관하고 권한을 유지합니다. 원문은 저장하지 않지만 UID·Gmail ID·해시·시각도 개인정보 메타데이터입니다.
- [ ] 복원 전 서비스와 일회성 실행이 모두 중지됐는지 확인합니다. 기존 `state`를 프로젝트의 `backups/state-before-restore-...`로 **보존한 뒤**, 복원본의 `postnaru.db`와 `identity`를 새 `state/`에 복사합니다. 권한은 디렉터리 0700, 파일 0600, 소유자는 Compose UID/GID입니다.
- [ ] 복원 뒤 먼저 `status`로 스키마/identity/계정 결합을 확인합니다. 이 단계는 원격 쓰기를 하지 않습니다.
- [ ] **백업 이후 원격 쓰기가 없었던 최신 정지 시점 백업만 자동 재개 대상으로 삼습니다.** 오래된 백업은 이미 Gmail에 복사했으나 백업에 없는 작업을 재전송할 수 있습니다. 자동으로 오래된 백업 여부를 판별할 외부 원장이 없으므로, 그런 복원은 계속 정지하고 대응 이력을 조사합니다. 삭제된 DB를 새 `activate`로 대신하지 않습니다.
- [ ] 업데이트는 정지 → 백업 → 새 이미지 빌드 → `check-config`/`status` → 승인된 기존 실행 방식으로 재시작합니다. 지원하지 않는 DB 스키마는 중지하며 자동 마이그레이션하지 않습니다. 상태를 되돌리는 롤백은 위 오래된 백업 위험을 함께 검토합니다.
- [ ] 제거할 때 `docker compose down`으로 서비스만 제거합니다. `state/`, `backups/`, `secrets/`는 자동 삭제하지 않습니다. 더 이상 사용하지 않는 인증은 공급자 계정에서 별도로 폐기합니다.

`docker system prune`, `down -v`, 상태 폴더/볼륨 삭제는 이 절차에 없습니다. **상태 볼륨 삭제는 단순 캐시 삭제가 아니며 신규 경계·복사 기록·읽음 이력을 잃습니다.** DB는 Gmail에서 메시지가 삭제돼도 유지합니다.

## 6. 장애 대응

| 상태/오류 | 행동 |
|---|---|
| `authentication`, `permission` | 대상 계정·IMAP 사용/앱 비밀번호·OAuth 만료/범위를 확인. 로컬 파일로 재인증하고 재시작 |
| `rate-limit`, `provider-transient`, `network` | 백오프 상태 확인. 폴링 간격/메일량을 점검. 제공자 오류 본문은 로그에 저장하지 않음 |
| `capacity`, `storage-full` | Gmail 용량과 호스트/Docker 디스크를 각각 확인. 프로그램 밖 데이터를 자동 삭제하지 않음 |
| `held / ambiguous-arrival` | 과거 이동·경계 초·동일 원문+수신 시각 충돌 가능성. 자동 해제/복사하지 않음 |
| `in_flight` | 원격에 있을 수도 있음. 자동 재전송 금지. 다음 재확인에서 작업 표식+해시가 유일하게 일치할 때만 연결 |
| `uncertain` 읽음 이벤트 | 이미 반영됐을 수 있음. 재실행하지 않으며 사람 확인 필요. 새 Gmail 전환만 새 이벤트로 처리 |
| `uidvalidity-changed`, `uidnext-regressed` / blocked folder | 0을 포함한 UIDVALIDITY 변경 또는 UIDNEXT가 저장된 관측 최댓값보다 후퇴함. 해당 폴더를 동결하고 UID 재추정·Message-ID 매칭으로 해제하지 않음 |
| `source-missing`, `source-content-changed` | 원본 이동/삭제/원문 또는 서버 수신 시각 변경 확인. 같은 본문이라도 수신 시각이 다르면 보류하며, 다른 UID로 읽음을 옮겨 적용하지 않음 |
| `incomplete-source-body` | RFC822.SIZE와 받은 바이트 불일치. 원문 복사 없이 대기열에서 재시도 |
| `imap-missing-uid-metadata` | UIDVALIDITY/UIDNEXT 누락 또는 UIDNEXT 0. 명시적인 UIDVALIDITY 0은 호환 처리하지만, 누락을 0으로 대신하지 않음 |
| `copy-content-unverified` | Gmail raw 재작성 가능성. 실제 원문 보존 시험 전 운영 중지. 자동 MIME 보정 없음 |
| `state-missing-restore-required`, `state-corrupt`, `activation-incomplete` | 해당 디렉터리를 보존하고 백업/활성화 경계를 조사. 조용한 재초기화 없음 |
| `instance-locked` | 다른 작업이 실행 중. 잠금 파일 삭제로 우회하지 않음 |

보류 해제/강제 재전송 명령은 제공하지 않습니다. 수동 SQL 변경으로 의도를 지우지 말고 보존본을 만든 후 해당 작업의 근거를 조사합니다. 불확실 상태가 정확히 해소되지 않으면 새 복사는 하지 않습니다. 독립적인 메시지/메일함은 계속 처리할 수 있습니다.

## 실제 메일 시험

전용 폴더에서 새 메일 최대 3건을 대조하는 순서와 종료 후 정리 방법은 [제한 시험 절차](gmail-imap-test.md#나중에-새-메일-최대-3건으로-직접-시험하기)를 참고하세요. API 방식을 시험할 때는 그 문서의 IMAP용 명령 대신 여기의 `bridge` 서비스와 OAuth 설정을 사용하고, 운영용 상태와 분리한 새 디렉터리를 마운트하세요. 공개된 실계정 검증 범위는 [검증 기록](verification.md)에 있습니다.
