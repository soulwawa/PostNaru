# PostNaru 운영

## 계정 설정과 연결 검사

네이버와 Gmail의 주소·앱 비밀번호는 저장소 루트의 `.env`에 넣습니다. 이 파일을 수정한 뒤 새로 실행하는 컨테이너부터 변경값이 적용됩니다. 기본 설정은 이미지에 포함되며 상태는 Compose 프로젝트의 `state` 볼륨에 저장합니다. [클론 후 설정](../README.md#클론-후-설정하기)

```sh
docker compose run --build --rm bridge check-config
docker compose run --rm bridge check
```

위 명령은 필요할 때 개별적으로 실행하는 검사입니다. `check-config`는 두 주소와 앱 비밀번호 형식을 로컬에서 검사합니다. `check`는 두 메일 서버에 로그인한 뒤 대상 네이버 메일함별로 안 읽은 통수와 설정 기본값으로 처음 가져올 통수를 표시합니다. 본문을 열거나 메일·라벨·상태 DB를 쓰지 않습니다. 메일함이 크면 플래그와 수신 시각 조회에 시간이 걸릴 수 있습니다.

`docker compose run --rm -T bridge check`는 JSON을 출력합니다. `unread_total`은 안 읽은 통수, `initial_total`은 새 설치의 최초 가져오기 대상 통수, `zero_uidvalidity_folders`는 UIDVALIDITY 0을 반환한 메일함 수입니다. 미리보기는 검사 시점의 네이버 상태를 기준으로 합니다. 이미 운영 중인 설치의 대기열은 `status`로 확인합니다.

UIDVALIDITY 0은 허용하되, 실행 시 UIDNEXT 관측 최댓값과 각 메시지의 원문·서버 수신 시각을 검증합니다. 서버가 이 값들을 모두 그대로 재사용하면 재생성을 완전히 구별할 수 없으므로, 네이버 메일함을 복원·재삽입한 뒤에는 기존 상태로 자동 재개하지 않습니다.

## 활성화와 제한 시험

실제 복사 시험은 비어 있는 전용 폴더와 별도 상태 볼륨을 사용합니다. 운영 INBOX로 바로 실행하면 그사이 도착한 다른 새 메일도 복사될 수 있습니다. [제한 시험 명령과 정리 순서](gmail-imap-test.md)

`./scripts/start.sh`는 첫 실행에서 두 계정의 연결을 검사하고, 선택한 메일함과 범위로 예상 통수를 계산합니다. 이때 서버에는 읽기 전용으로 접근합니다. 마지막 화면에서 **이 설정으로 시작**을 선택하고 Enter를 누르면 각 폴더의 UIDNEXT와 대상 메일의 UID·서버 수신 시각을 저장하고 서비스를 시작합니다. `activate`를 단독으로 호출하는 제한 시험은 설정 파일의 메일함과 `INITIAL_IMPORT` 값을 사용합니다. [선택 가능한 범위](../README.md#처음에-과거-메일도-가져오기)

활성화가 끝난 뒤 재시작하면 저장한 목록에서 이어갑니다. 새로 발견한 메일은 대기 중인 과거 메일보다 먼저 처리합니다. `add-folder`는 새 폴더를 추가한 시점 이후의 메일부터 받습니다. 첫 활성화 도중 연결이 끊겨 폴더와 작업이 모두 롤백됐다면 같은 볼륨에서 `./scripts/start.sh`를 다시 실행하세요. 이때는 성공한 활성화의 시각이 기준이 됩니다. 기존에 일부 폴더가 저장된 불완전 상태나 손상된 상태는 보존하고 원인을 확인하세요.

`once`는 복사 시도 상한만 줄입니다. 이미 관리하는 메시지의 읽음 관측/반영은 계속하므로, 좁은 시험에는 전용 네이버 폴더와 별도 상태를 사용합니다. Gmail 스팸함·휴지통에서 찾은 메일은 `held`에 집계합니다. 다른 미해결 오류가 있으면 `once`는 종료 코드 1을 반환하며 독립적인 작업은 완료됐을 수 있습니다.

실제 INBOX 시험에 일반 `once --max-copies 3`을 쓰면 동시에 도착한 일반 메일까지 대상이 될 수 있습니다. 실제 INBOX에서 시험 메일만 허용하려면 별도 상태와 `tests/inbox_canary.rs`의 허용 목록 기반 시험을 사용합니다. 준비된 최대 3개 UID·원문 해시·수신 시각만 통과시키고 일반 실행과 같은 동기화 엔진을 호출합니다. 시험 목록의 지문도 DB에 고정합니다. **이 INBOX 시험 상태는 일반 `once`/`run`에 사용하거나 운영 상태로 승격하지 않습니다.** 다른 신규 UID를 의도적으로 제외한 시험 전용 이력입니다.

첫 실행 메뉴에는 받은메일함과 네이버 IMAP 목록에 있는 청구·결제, 프로모션, SNS, 카페가 표시됩니다. 직접 선택해 시작한 설치는 확인한 메일함만 처리합니다. 나중에 다른 스마트메일함이 보여도 추가하려면 `add-folder`를 실행하세요. 기존에 활성화한 볼륨은 기존 정책과 이력으로 재개합니다. 예전 개인 TOML은 `smart_folders = true`를 명시해야 기본 스마트메일함을 조회합니다.

개인 메일함을 포함하려면 `.env`에 `NAVER_EXTRA_FOLDERS='["업무", "영수증"]'`처럼 이름을 입력합니다. 처음 시작할 때는 이 메일함들도 메뉴에서 고를 수 있습니다. 이미 운영 중이라면 서비스를 멈춘 뒤 `docker compose run --rm bridge add-folder '업무'`처럼 새 메일함별로 시작점을 저장하고 `./scripts/start.sh`로 재개하세요. 기존 버전의 볼륨에서 스마트메일함을 추가할 때도 같은 방법을 사용합니다. Gmail에서 붙일 라벨은 시작 확인 화면의 **Gmail 라벨**에서 정합니다. [Gmail 라벨 설정](../README.md#gmail-라벨-선택하기)

## 실행, 관측, 중지

터미널에서 `./scripts/start.sh`를 실행합니다. 처음에는 메일함 선택 → 범위 선택 → 시작 확인 순서로 진행합니다. 메일함을 바꾸면 선택한 메일함의 안 읽은 합계가 즉시 바뀝니다. 시작 확인에는 범위 대상, 전송 이력으로 제외된 통수, 실제로 가져올 예정인 합계가 표시됩니다. 넓은 터미널에서는 제외된 메일이 어느 메일함에 있는지도 볼 수 있습니다.

`Esc`는 한 단계 뒤로 돌아갑니다. 범위 선택과 시작 확인 화면에서는 방향키로 **이전 단계**를 골라도 됩니다. 시작 확인에서 라벨을 직접 편집하다 `Esc`를 누르면 직전 이름을 유지하고 하단 버튼으로 돌아갑니다. 첫 화면의 `Esc`와 각 메뉴의 `Q`는 설정을 종료합니다. 입력 중 전체를 취소하려면 `Ctrl+C`를 쓰세요.

시작 확인 화면의 커서는 **취소**에서 시작합니다. 어느 하단 버튼에서든 `↑`를 누르면 라벨 이름을 바로 고칠 수 있습니다. 입력 후 `Enter`로 이름을 적용하고, 하단에서 `←`·`→`로 **이 설정으로 시작**을 골라 확정하세요. 기본값으로 복원하거나 끄려면 하단에서 `↑` 다음 `Enter`로 라벨 옵션을 엽니다. 하단에서 `S`(시작) 또는 `R`(메일함 선택으로 이동)을 입력하고 Enter를 눌러도 됩니다. 이미 활성화된 같은 계정의 볼륨에서는 저장된 이력으로 재개합니다.

IMAP으로 과거 메일을 가져올 때는 하단에서 `Space`로 **Gmail에서 이미 읽은 메일도 네이버에서 읽음으로 표시**를 켜거나 끕니다. 방향키로는 `↑`를 두 번 눌러 항목으로 이동한 뒤 `→`로 켜고 `←`로 끕니다. `Esc`로 하단 버튼에 돌아갑니다. 처음에는 꺼짐이며 **이 설정으로 시작**을 확정하면 해당 볼륨에 선택을 저장합니다. 기존 설치에서는 서비스를 멈춘 뒤 `./scripts/start.sh`에서 **설정 다시 선택**을 고르세요. 메일함·범위·라벨·읽음 설정이 이전 값으로 열리고 마지막에 확정해야 저장됩니다. 변경한 읽음 설정은 앞으로 처음 연결할 기존 Gmail 메일에 적용됩니다.

```sh
./scripts/start.sh
docker compose logs --tail 50 bridge
docker compose run --rm bridge status
docker compose exec bridge postnaru health --liveness
docker compose exec bridge postnaru health
docker compose stop bridge
```

터미널에서 시작하면 선택한 메일함의 완료·재시도·보류·대기 통수가 처리 중에 갱신됩니다. 시간 초과가 나면 기존 Gmail 메일 검색, 이전 전송 확인, 라벨 확인 등 어느 작업에서 기다렸는지도 표시됩니다. `Ctrl+C`는 진행 화면을 닫습니다. 실행 중 다시 `./scripts/start.sh`를 열면 진행 상황을 볼 수 있습니다.

`status.running`/`health --liveness`는 OS 잠금 소유를 확인합니다. `last_success`는 최근 정상 주기, `last_cycle`은 최근 주기 시작 시각입니다. `health`는 잠금, 최근 성공 시각, 마지막 오류를 함께 검사합니다. Gmail 스팸함·휴지통에서 찾은 메일은 그 건만 보류하고 나머지를 계속 처리합니다. 이 보류만 남으면 주기는 성공입니다. 계정 오류, 다른 미해결 보류, 읽음 반영 결과 불확실 등은 상태 점검에 계속 표시됩니다. `last_*` 값은 Unix 초이고 `copies`, `events`, `issues`, `blocked_folders`는 처리 상태를 나타냅니다.

잠금은 같은 상태 디렉터리를 공유하는 실행을 막습니다. 계정 쌍마다 하나의 운영 상태를 사용하며, DB 복제본을 다른 경로에 두고 동시에 실행하지 않습니다. 전용 시험 상태는 운영 전 별도로 종료합니다.

`./scripts/start.sh`로 시작한 컨테이너는 Docker가 재시작될 때도 자동으로 실행됩니다(`unless-stopped`). 직접 `stop`한 뒤에는 같은 시작 명령으로 재개하세요. 호스트 재부팅 후 동기화를 계속하려면 Docker 자체도 실행 중이어야 합니다.

SIGTERM/SIGINT는 현재 대기를 취소하고 종료합니다. 진행 중 원격 쓰기는 다음 실행에서 불확실 상태로 복구합니다. `stop_grace_period`는 20초입니다. 인증/권한/용량 오류는 최대 1시간 간격, 기타 재시도는 30초부터 지수 백오프하며 상태를 DB에 남깁니다. 글로벌 연결 실패도 백오프합니다. 성공 주기 간 대기는 설정된 폴링 주기입니다. 읽음 지연은 대기 시간에 처리·통신 시간과 재시도를 더한 값이며 실시간을 보장하지 않습니다.

## 백업, 복원, 업데이트

운영 서비스와 같은 상태를 쓰는 일회성 명령을 모두 중지한 뒤, 볼륨을 통째로 백업합니다. SQLite DB와 WAL, 계정 결합 정보가 같은 정지 시점에 보존됩니다. 보관 파일에는 메일 식별 정보가 포함됩니다.

```sh
docker compose stop bridge
umask 077
mkdir -p backups
docker compose run --rm -T --entrypoint tar bridge -C /state -cf - . > "backups/state-$(date +%Y%m%d-%H%M%S).tar"
```

복원할 때는 원래 볼륨을 보존하고 같은 계정·전송 방식의 **새 빈 볼륨**에 최신 정지 시점 백업을 풉니다. 그 볼륨에서 `status`로 계정 결합을 확인한 후 재개합니다. 예전 백업 뒤 Gmail에 새 쓰기가 있었다면 먼저 기록을 대조해야 합니다. 과거 시점으로 되돌리면 복사가 중복될 수 있습니다. 프로그램의 `backup --output`도 쓰기 가능한 새 경로에 SQLite 백업과 identity를 함께 생성합니다.

온보딩에서 정한 Gmail 라벨은 같은 상태 볼륨에 저장합니다. 업그레이드 전 이미 활성화한 볼륨은 첫 실행 시 이전 라벨 설정을 한 번 이관합니다. 구형 계정 결합 형식에서 별도 이름을 썼다면 개인 TOML의 `gmail_label`에 당시 이름이 있어야 합니다. 전송 결과 확인 중인 메일은 각 작업에 기록된 원래 라벨로 대조합니다.

온보딩에서 저장한 선택을 초기화하려면 서비스를 중지하고 `docker compose run --rm bridge reset-onboarding`을 실행하세요. 다음 `./scripts/start.sh`는 첫 설치처럼 현재 설정에서 사용할 수 있는 메일함을 모두 선택하고, 설정 파일의 기본 라벨과 읽음 반영 꺼짐으로 열립니다. 최초 범위는 `.env`의 `INITIAL_IMPORT`를 따르며 비어 있으면 **새 메일부터**입니다. 최종 확인 전까지 대기열과 메일별 전송·라벨·읽음 기록은 보존합니다. 시작을 확정하면 아직 보내지 않은 메일을 새 범위로 계산합니다. **현재 안 읽은 메일 전부**를 골랐을 때는 선택한 메일함에서 지금도 안 읽었고 원래 수신 시각이 일치하는 미확정 메일도 합계에 포함합니다. 전송을 확정했거나 이후 Gmail에서 삭제된 메일은 제외합니다.

일반 재시작은 이전 전송 표식과 원문이 일치하는 메일을 먼저 복구합니다. 최초 범위의 과거 메일을 IMAP으로 처리할 때는 날짜 제한 없이 Gmail 원본도 찾습니다. 전체보관함에서 원문이 일치하는 한 통을 찾으면 해당 Gmail ID와 읽음 상태를 저장하고 선택한 라벨을 붙입니다. 중지된 기존 설치도 같은 볼륨에서 `./scripts/start.sh`를 실행하면 미확정 건과 대기 건을 이 방식으로 처리합니다.

이미 전송 결과가 불확실한 메일은 일반 재시작에서 조회만으로 대상을 확정할 수 있으면 연결합니다. 재설정에서 **미확정 N통 포함**을 확인하고 시작한 건은 모든 Gmail 조회가 성공한 뒤에도 메일을 찾지 못하면 네이버 원문과 수신 시각을 검증하고 한 번 다시 전송합니다. 검색 실패, 복수 후보, 원문 불일치는 보류합니다. 주기 로그의 `linked`는 기존 원본과 연결한 통수, `copied`는 새로 복사한 통수, `recovered`는 이전 전송 표식으로 복구한 통수입니다.

이전 버전에서 호스트 `./state`에 실제 이력이 있다면 새 Compose가 이를 자동으로 가져오지 않습니다. 이전 서비스를 중지하고 원본을 보존한 상태에서 같은 방식의 계정에 맞는 상태를 복원해야 합니다. 기존 Gmail API 이력과 새 IMAP 이력은 분리합니다. 비어 있지 않은 이전 설치에서 이력을 복구하는 용도로 `activate`를 실행하지 마세요.

업데이트 순서는 정지, 백업, 이미지 빌드, `check-config`와 `status` 확인, 재시작입니다. `docker compose down`은 서비스만 제거하고 `.env`와 상태 볼륨을 보존합니다. `down -v`는 볼륨 속 동기화 이력까지 지웁니다.

## 이전 Google Cloud 프로젝트 정리

예전에 Gmail API를 시험했다면 로컬 OAuth 파일 삭제와 Google 계정에 부여했던 권한 해제는 별도 작업입니다.

- **PostNaru 전용 프로젝트**라면 Google Cloud의 리소스 관리에서 프로젝트 ID를 대조하고 해당 행을 선택합니다. **삭제**를 누르고 확인창에 같은 프로젝트 ID를 입력한 뒤 **종료**를 누릅니다. 일반적으로 종료 후 30일 동안 프로젝트 복원을 요청할 수 있습니다. 일부 리소스는 더 일찍 삭제될 수 있습니다. [리소스 관리 콘솔](https://console.cloud.google.com/cloud-resource-manager) · [Google의 삭제·복원 안내](https://docs.cloud.google.com/resource-manager/docs/delete-restore-projects?hl=ko)
- **다른 서비스도 사용하는 프로젝트**라면 Google Auth Platform의 클라이언트 목록에서 PostNaru용 Desktop OAuth 클라이언트만 선택해 삭제합니다. [클라이언트 목록](https://console.cloud.google.com/auth/clients) · [OAuth 클라이언트 관리](https://support.google.com/cloud/answer/15549257?hl=ko)
- 이전 Gmail 접근 권한이 표시되면 Google 계정의 연결 목록에서 해당 앱을 열고 **세부정보 보기 → 액세스 권한 삭제**를 선택합니다. [Google 계정 연결 목록](https://myaccount.google.com/connections) · [연결 관리 안내](https://support.google.com/accounts/answer/13533235?hl=ko)

## 장애 대응

| 상태/오류 | 행동 |
|---|---|
| `authentication`, `permission` | 대상 계정의 IMAP 허용 여부와 앱 비밀번호를 확인. 변경한 뒤 새 컨테이너로 실행 |
| `gmail-label-invalid` | 기본 IMAP 방식은 영문·숫자·하이픈·밑줄로 된 사용자 라벨을 사용. 온보딩에서 **라벨 끄기**를 선택하거나 중지 후 `label --off`를 실행 |
| `account-or-transport-changed`, `account-or-label-changed` | 상태 볼륨을 만들 때 사용한 계정 쌍과 전송 방식을 확인. 예전 형식의 볼륨은 당시 라벨 이름도 확인 |
| `rate-limit`, `provider-transient`, `network` | 백오프 상태 확인. 폴링 간격/메일량을 점검. 제공자 오류 본문은 로그에 저장하지 않음 |
| `capacity`, `storage-full` | Gmail 용량과 호스트/Docker 디스크를 각각 확인. 프로그램 밖 데이터를 자동 삭제하지 않음 |
| `held / ambiguous-arrival` | 과거 이동·경계 초·동일 원문+수신 시각 충돌 가능성. 자동 해제/복사하지 않음 |
| `in_flight` | Gmail 도착 결과 미확정. 일반 실행에서는 이전 전송 표식을 확인하고, IMAP으로 가져올 과거 메일은 Gmail 기존 원본까지 대조합니다. |
| `marker_only` | IMAP 재설정에서 이번 범위에 포함되지 않은 미확정 건입니다. 이전에 보낸 메일의 전송 표식만 계속 조회합니다. |
| `linking`, `existing-link-unavailable` | 원문이 일치한 Gmail 메시지 ID를 저장했습니다. 다음 시도에 같은 ID와 원문을 다시 확인해 라벨 적용을 마칩니다. |
| `existing-original-mismatch`, `existing-multiple-matches`, `existing-already-linked`, `existing-mail-in-spam-or-trash` | 같은 Message-ID의 후보가 원본과 다르거나 여러 통이거나, 이미 다른 네이버 원본과 연결됐거나 스팸함·휴지통에 있습니다. 해당 건은 보류합니다. |
| `retry_requested` | 확정한 안 읽은 범위에 포함된 미확정 메일. 완전한 Gmail 조회에서 찾지 못한 경우 한 번만 다시 전송합니다. |
| `uncertain` 읽음 이벤트 | 이미 반영됐을 수 있음. 재실행하지 않으며 사람 확인 필요. 새 Gmail 전환만 새 이벤트로 처리 |
| `uidvalidity-changed`, `uidnext-regressed` / blocked folder | 0을 포함한 UIDVALIDITY 변경 또는 UIDNEXT가 저장된 관측 최댓값보다 후퇴함. 해당 폴더를 동결하고 UID 재추정·Message-ID 매칭으로 해제하지 않음 |
| `source-missing`, `source-content-changed` | 원본 이동/삭제/원문 또는 서버 수신 시각 변경 확인. 같은 본문이라도 수신 시각이 다르면 보류하며, 다른 UID로 읽음을 옮겨 적용하지 않음 |
| `incomplete-source-body` | RFC822.SIZE와 받은 바이트 불일치. 원문 복사 없이 대기열에서 재시도 |
| `imap-missing-uid-metadata` | UIDVALIDITY/UIDNEXT 누락 또는 UIDNEXT 0. 명시적인 UIDVALIDITY 0은 호환 처리하지만, 누락을 0으로 대신하지 않음 |
| `copy-content-unverified` | Gmail에서 해당 전송의 표식과 원문을 함께 확인하지 못했습니다. IMAP 과거 메일은 다음 조회에서 정확히 일치하는 기존 원본이 발견되면 연결합니다. |
| `state-missing-restore-required`, `state-corrupt`, `activation-incomplete` | 해당 디렉터리를 보존하고 백업/활성화 경계를 조사. 조용한 재초기화 없음 |
| `instance-locked` | 다른 작업이 실행 중. 잠금 파일 삭제로 우회하지 않음 |

보류 해제/강제 재전송 명령은 제공하지 않습니다. 수동 SQL 변경으로 의도를 지우지 말고 보존본을 만든 후 해당 작업의 근거를 조사합니다. 불확실 상태가 정확히 해소되지 않으면 새 복사는 하지 않습니다. 독립적인 메시지/메일함은 계속 처리할 수 있습니다.

이전 실계정 시험과 현재 IMAP 방식의 검증 범위는 별도로 기록했습니다. [검증 기록](verification.md)
