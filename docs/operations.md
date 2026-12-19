# PostNaru 운영

## 계정 설정과 연결 검사

[설치 폴더의 `.env`](installation.md#계정-입력)에 두 계정의 주소와 앱 비밀번호를 입력하세요. 파일을 바꾸면 새로 만드는 컨테이너부터 적용됩니다. 기본 설정은 Docker 이미지에, 연동 이력은 Compose의 `state` 볼륨에 들어 있습니다.

연동을 시작하기 전에 연결만 확인하려면 설치 폴더에서 실행하세요. 이미지가 없으면 먼저 빌드합니다.

```sh
(
  set -e
  ./scripts/check-platform.sh
  if ! docker image inspect postnaru:local >/dev/null 2>&1; then
    docker compose --profile live build bridge
  fi
  docker compose run --rm --no-deps bridge check-config
  docker compose run --rm --no-deps bridge check
)
```

- `check-config`는 이메일 주소와 앱 비밀번호의 형식만 검사합니다.
- `check`는 두 계정에 로그인한 뒤 네이버 메일함별로 안 읽은 메일이 몇 통인지, 처음 설치한다면 몇 통을 가져올지 보여 줍니다. 본문을 열거나 메일, 라벨, 상태 DB를 바꾸지 않습니다.

`check-config`와 `status`는 터미널에서 한국어로 안내합니다. 스크립트에서는 `docker compose run --rm -T bridge status`처럼 `-T`를 쓰면 JSON을 받습니다. 명령 뒤에 `--human` 또는 `--json`을 붙여 출력 형식을 지정할 수도 있습니다.

기본 설정에서는 `EXAMINE`으로 시작점을 확인하고 `UID SEARCH UNSEEN UNDELETED`로 안 읽은 메일을 셉니다. 이전 메일까지 가져오도록 설정했을 때만 메일별 읽음 상태와 수신 시각을 조회합니다.

`docker compose run --rm -T bridge check`의 JSON 결과는 검사 시점의 네이버 메일함을 기준으로 합니다.

| 항목 | 의미 |
| --- | --- |
| `unread_total` | 현재 안 읽은 메일 수 |
| `initial_total` | 처음 설치할 때 가져올 예상 메일 수 |
| `zero_uidvalidity_folders` | UIDVALIDITY가 0인 메일함 수 |

연동 중이라면 `status`로 대기 중인 메일 수를 확인하세요.

UIDVALIDITY가 0이어도 연동할 수 있습니다. PostNaru는 기록해 둔 UIDNEXT 최댓값과 메일 원문, 서버 수신 시각을 대조합니다. 서버가 이 값을 모두 재사용하면 새로 만든 메일함을 구분하지 못할 수 있습니다. 네이버 메일함을 복원하거나 메일을 다시 넣었다면 기존 이력으로 자동 재개하지 마세요.

## 활성화와 제한 시험

### 처음 시작할 때

`./scripts/start.sh`는 두 계정에 연결한 뒤 [선택한 범위](settings.md#처음-가져올-범위)에 해당하는 메일이 몇 통인지 확인합니다. 여기까지는 조회만 합니다. **이 설정으로 시작**을 선택하고 Enter를 누르면 메일함별 시작점(UIDNEXT)과 대상 메일의 UID, 서버 수신 시각을 저장한 뒤 연동을 시작합니다.

- 빈 볼륨에서 `activate`만 실행하면 `onboarding-confirmation-required`로 중단됩니다. 시험용 `activate --interactive`에서도 사람이 시작을 확정해야 합니다. `--if-needed`로 확인 없이 재개할 수 있는 건 이미 활성화한 볼륨뿐입니다.
- 처음 설정하다 연결이 끊겨 아무것도 저장되지 않았다면 같은 볼륨에서 `./scripts/start.sh`를 다시 실행하세요. 설정을 마친 시점이 시작점이 됩니다. 일부 메일함만 저장됐거나 이력이 손상됐다면 그대로 보존하고 원인을 확인하세요.
- 재시작하면 저장한 목록에서 이어갑니다. 새로 도착한 메일을 대기 중인 과거 메일보다 먼저 처리합니다.

### 메일함 추가

처음에는 받은메일함과 네이버 IMAP에 보이는 스마트메일함(청구·결제, 프로모션, SNS, 카페) 중에서 선택합니다. 개인 메일함도 고르려면 `.env`에 `NAVER_EXTRA_FOLDERS='["업무", "영수증"]'`처럼 이름을 적으세요. 예전 설정 파일(TOML)을 쓴다면 `smart_folders = true`를 지정해야 스마트메일함이 보입니다.

새로 생긴 메일함은 자동으로 추가되지 않습니다. 연동을 멈추고 `docker compose run --rm bridge add-folder '업무'`처럼 메일함별로 한 번씩 실행한 뒤 `./scripts/start.sh`로 재개하세요. 기존 설정과 이력은 유지됩니다. 새 메일함에서는 등록한 시점부터 도착한 메일만 가져옵니다. [Gmail 라벨 설정](settings.md#gmail-라벨)

### 시험 메일만 가져오기

[빈 시험 폴더와 별도 볼륨](gmail-imap-test.md)을 쓰세요. `once --max-copies N`은 한 번 실행할 때 복사와 휴지통 처리를 **각각 최대 N통**까지 시도합니다. 이미 연동한 메일은 계속 읽음 상태를 확인하고 반영합니다.

별도로 처리를 승인하지 않은 기존 스팸함·휴지통 메일은 `held`에 집계합니다. 다른 오류가 남아 있으면 `once`는 종료 코드 1을 반환합니다. 문제가 없는 메일은 이미 처리했을 수 있습니다.

**실제 받은메일함에서 `once --max-copies 3`을 실행하면 개인 메일까지 가져올 수 있습니다.** [개발자용 INBOX 시험](../tests/inbox_canary.rs)에는 별도 볼륨과 시험 목록이 필요합니다. 목록에 등록한 최대 3통의 UID, 원문 해시, 수신 시각을 대조하고 일반 동기화 엔진으로 처리합니다. 목록의 지문도 DB에 저장합니다.

이 시험은 다른 새 메일을 의도적으로 건너뜁니다. 시험 이력을 일반 `once`나 `run`에 사용하거나 운영용으로 전환하지 마세요.

## 실행, 관측, 중지

설치 폴더에서 필요한 명령을 골라 실행하세요.

| 목적 | 명령 |
| --- | --- |
| 연동 시작 또는 진행 화면 다시 열기 | `./scripts/start.sh` |
| 최근 로그 50줄 보기 | `docker compose --profile live logs --tail 50 bridge` |
| 저장된 처리 현황 보기 | `docker compose run --rm bridge status` |
| 프로세스 실행 여부 확인 | `docker compose --profile live exec bridge postnaru health --liveness` |
| 동기화가 정상적으로 진행되는지 확인 | `docker compose --profile live exec bridge postnaru health` |
| 연동 중지 | `docker compose --profile live stop bridge` |

진행 화면에서 `Ctrl+C`를 누르면 화면만 닫힙니다. 연동까지 멈추려면 `S`를 누르세요. 처음에는 **계속 연동**이 선택되어 있습니다. `→`로 **연동 종료**를 선택하고 Enter를 누르면 중지합니다. `Esc`로 취소할 수 있습니다.

재시작 화면에서 **지난번 처리 결과**와 **이어서 시작하면**을 확인하세요. `[`·`]`로 페이지를 넘기고 `→`로 상세 정보를 열거나 `←`로 돌아갈 수 있습니다. 그대로 쓰려면 **이어서 시작**, 바꾸려면 [**설정 다시 선택**](settings.md)을 고르세요.

### 진행 화면 읽기

상단에서 현재 작업과 마지막 활동 시각을 확인하세요. 메일 수가 그대로여도 Gmail에서 읽음 상태를 확인하거나 네이버에 반영하는 동안에는 마지막 활동 시각이 바뀝니다.

| 화면 표시 | 의미와 확인 방법 |
| --- | --- |
| **처리 중** | 지금 하는 작업이 옆에 표시됩니다. |
| **대기 중** | 다음 확인까지 남은 시간입니다. 기본값은 한 번 처리를 마친 뒤 60초입니다. |
| **재시도 대기** | 오류가 나서 잠시 멈췄습니다. 다시 시도할 때까지 남은 시간이 표시됩니다. |
| **진행 확인 지연** | 60초 동안 작업 신호가 없었습니다. 신호가 오면 **처리 중**으로 돌아갑니다. |
| **연동 멈춤** | 해당 메일함에서 새 메일을 가져오지 못합니다. Enter로 원인을 확인한 뒤 [메일함을 점검하세요](#네이버에서-최신-메일을-이동한-뒤-새-메일이-오지-않을-때). |

화면과 서비스의 연결이 끊기면 상태를 확인할 수 없다는 안내가 나옵니다. 실제로 서비스가 종료된 경우에는 중지됐다고 표시합니다.

#### 메일 수 읽기

**전체**는 선택한 메일함에서 PostNaru가 추적하는 메일 수입니다. 한 통 이상인 항목만 보입니다. 알림을 닫으면 **표시 중**에는 화면에 남은 메일만 집계합니다.

- **연동 완료 1통**과 **네이버 읽음 반영 대기 1통**은 같은 한 통일 수 있습니다. Gmail에 도착했고, 네이버에 읽음 표시를 하는 일만 남았습니다. **네이버 휴지통 이동 대기**도 마찬가지입니다. 아직 네이버에 변경을 요청하기 전이므로 연동이 재개되면 Gmail을 다시 확인합니다. 그사이 취소한 변경은 반영하지 않습니다.
- **기존 2통 + 이번 25통**은 지금까지 건너뛴 메일이 총 27통이라는 뜻입니다. 다시 시작해도 이전 기록이 남습니다.
- **자동 재확인**은 저장을 거절당한 메일을 다시 보내거나 라벨을 확인하는 등 PostNaru가 다시 시도할 작업입니다.
- **도착 확인 중**은 보내는 도중 응답이 끊긴 경우입니다. Gmail에 이미 도착했는지만 조회합니다. 자동으로 다시 보내면 두 통이 생길 수 있습니다. 두 종류가 섞여 있으면 **처리 확인 중**으로 표시하고, 그중 도착 여부만 조회하는 통수를 따로 알려 줍니다.

Enter를 누르면 읽음 반영 결과, 네이버 휴지통으로 옮긴 메일 수, 최근 오류 코드와 사유별로 건너뛴 메일 수를 볼 수 있습니다. Enter로 다음 쪽을 보고 마지막 쪽에서 접으세요.

#### Gmail 스팸함이나 휴지통 때문에 건너뛴 메일

진행 화면에 **제목**과 **Gmail**, **네이버**에서의 현재 위치가 나옵니다. 네이버에서는 원래 메일함과 휴지통을 확인합니다. 다른 폴더로 옮겼거나 삭제해 찾을 수 없으면 **위치 확인 안 됨**으로 표시합니다.

- `←`·`→`로 한 통씩 넘기세요. Enter로 상세 정보를 열면 위치를 다시 확인합니다. 제목은 터미널에만 표시되고 읽음 상태는 그대로입니다.
- **`D` 이 알림 닫기**는 지금 보이는 스팸함·휴지통 알림만 숨깁니다. 재시작해도 해당 알림은 다시 뜨지 않습니다. 메일과 이력은 남습니다. 닫는 사이 목록이 바뀌면 새 목록부터 보여 줍니다.

#### 네이버 휴지통으로 옮겼는지 확인할 때

이동 요청을 보낸 뒤 응답이 끊겨도 같은 요청을 다시 보내지 않습니다. 다음 동기화 때 원래 메일함과 휴지통을 조회합니다. 메일 번호가 바뀌어도 원문과 받은 시각이 일치하는 메일이 휴지통에만 한 통 있으면 이동 완료로 기록합니다.

원래 메일함으로 복원했거나 같은 메일이 여럿이면 결과를 확정할 수 없습니다. 알림은 계속 표시되며 15분 뒤부터 다시 확인합니다. 기다리지 않으려면 **`R` 지금 다시 확인**을 누르세요. 요청을 보내기 전에 실패했다면 설정과 양쪽 메일 상태를 확인한 뒤 이동을 다시 시도합니다.

`docker compose --profile live logs bridge`에서 처리 결과를 시간순으로 볼 수 있습니다. **이번에 마치지 못한 확인**은 방금 끝내지 못한 작업만, **동기화 기록에 남은 확인 항목**은 이전 실행에서 남은 메일과 읽음 처리 문제까지 보여 줍니다.

### Docker 상태 읽기

`health --liveness`와 `status.running`은 프로세스가 실행 잠금을 갖고 있는지만 확인합니다. 실제로 동기화가 진행되는지는 `health`로 확인하세요.

- **대기 중**에는 최근에 동기화에 성공했는지 확인합니다. 첫 동기화가 길어져도 Gmail 계정을 확인했고 작업 신호가 계속 오면 정상입니다.
- **일부 메일만 건너뛰면** 나머지 메일을 정상적으로 처리하는 동안 `health`는 성공할 수 있습니다. 크기 제한이나 원문 불일치 등 사유는 `status`와 진행 화면에 남습니다. `once`는 확인할 문제가 남으면 종료 코드 1을 반환합니다.
- **계정이나 메일함에 문제가 있거나** 전송이나 네이버 변경 결과를 확인할 수 없으면 `health`가 실패합니다. 동기화 도중 60초 이상 작업 신호가 없어도 마찬가지입니다. 설정한 검사 간격과 연속 실패 횟수에 따라 Docker에 `unhealthy`가 표시됩니다.

`docker compose run --rm bridge status --json`에서 `last_cycle`은 최근에 메일함 확인을 시작한 시각이고, `last_success`는 마지막으로 확인을 정상 완료한 시각입니다. 둘 다 Unix 시간(초)입니다. 메일별·메일함별 상태는 `copies`, `events`, `issues`, `blocked_folders`에서 확인하세요.

**오류가 나도 연동 이력이 담긴 볼륨을 삭제하지 마세요.** 같은 디렉터리에서는 잠금이 중복 실행을 막지만 다른 경로에 복사한 DB까지 보호하지는 못합니다. 두 계정에 연결된 서비스는 하나만 실행하세요. 운영 전에 시험용 서비스도 종료하세요.

재시작 정책은 `unless-stopped`입니다. 재부팅 후에도 동기화를 계속하려면 Docker가 실행 중이어야 합니다.

### 종료와 재시도

- `SIGTERM`이나 `SIGINT`를 받으면 대기를 취소하고 종료합니다. Docker가 기다리는 시간(`stop_grace_period`)은 20초입니다. 메일 서버에 변경을 요청한 뒤 응답을 받지 못했다면 다음 실행에서 결과를 확인합니다.
- 일시적인 연결 오류가 반복되면 기본 설정에서 1분, 2분, 4분, 이후 5분 간격으로 다시 시도합니다. 직접 설정한 조회 간격이 더 길면 그 간격을 따릅니다. 인증·권한·용량 오류나 서버의 요청 횟수 제한이 걸리면 최대 1시간 기다립니다.
- 진행 화면에 **`T` 지금 재시도**가 보이면 대기를 끝내고 바로 확인할 수 있습니다. 서버의 요청 횟수 제한은 유지됩니다. `T`를 눌러도 도착 여부가 불분명한 메일을 다시 보내지는 않습니다.
- 읽음 요청에 대한 응답을 받지 못하면 다음 동기화 때 네이버 원본을 조회합니다. 원문과 수신 시각이 같고 이미 읽음이면 완료로 기록합니다. 안 읽음으로 되돌렸거나 원본을 확인할 수 없으면 같은 요청을 반복하지 않습니다.

### 메일 한 통 복구

Gmail IMAP을 쓰고 있고, 네이버에는 원본이 남아 있는데 Gmail에서 메일을 찾을 수 없을 때 사용하세요. **두 계정의 메일은 확인 단계에서 바뀌지 않습니다.**

1. 진행 화면에서 `S`를 누르고 **연동 종료**를 선택하세요. 화면을 닫았다면 `docker compose --profile live stop bridge`를 실행하세요.
2. 설치 폴더에서 `docker compose run --rm bridge recover`를 실행하세요.
3. 목록에서 한 통의 번호를 입력하고 제목과 받은 시각(한국 시간)을 확인하세요. 그냥 Enter를 누르면 취소됩니다.
4. 진행하려면 `복구`를 입력한 뒤 Enter를 누르세요. `./scripts/start.sh`에서 **이어서 시작**을 선택하면 예약한 메일을 처리합니다.

| 복구하는 이유 | 다음 연동에서 하는 일 |
| --- | --- |
| Gmail 도착 여부를 알 수 없음 | 전체보관함·스팸함·휴지통을 검색합니다. 같은 메일을 한 통 찾으면 기존 메일을 확인합니다. 검색이 모두 성공했고 찾지 못했을 때만 한 번 더 보냅니다. Gmail 검색에서 빠진 메일은 중복될 수 있습니다. |
| 연동 시작 시각과 겹치거나 원문과 수신 시각이 같은 메일이 여럿임 | 선택한 네이버 원문을 `original.eml` 파일로 첨부해 Gmail에 저장합니다. |
| 원문에 PostNaru가 사용하는 헤더가 이미 있거나 줄바꿈 형식이 다름 | 같은 방식으로 원문 파일을 첨부합니다. |

원문 파일로 복구한 메일을 Gmail에서 읽거나 휴지통에 넣어도 네이버 원본은 그대로입니다. 첨부용으로 변환한 뒤 크기 제한(기본 25,000,000바이트)을 넘으면 저장하지 않습니다.

이전 버전에서 전송을 마치지 못한 경우, 당시 기록만으로 Gmail이 저장을 거절했는지 알 수 없으면 **도착 확인 중**에 남습니다. Gmail 스팸함이나 휴지통에서 같은 메일을 찾아 건너뛴 경우는 복구 목록에서 제외합니다.

## 백업, 복원, 업데이트

아래 명령은 기본 Compose 설정을 기준으로 합니다. 다른 폴더에서도 같은 Docker 볼륨을 쓸 수 있으니 먼저 운영 폴더와 프로젝트 이름을 확인하세요. 서비스 중지, 업데이트, 재개는 사용자가 요청한 작업만 진행하세요.

### 연동 이력 백업

아래 명령은 **연동을 중지합니다.** 다른 컨테이너가 볼륨을 쓰고 있으면 백업을 중단합니다. 백업에는 SQLite DB, 계정 연결 정보, 메일 식별자가 들어갑니다. 앱 비밀번호가 있는 `.env`는 따로 보관하세요.

```sh
(
  set -eu
  umask 077
  volume="${COMPOSE_PROJECT_NAME:-postnaru}_state"
  docker volume inspect "$volume" >/dev/null
  docker compose --profile live stop bridge
  users=$(docker ps -q --filter "volume=$volume")
  test -z "$users" || { echo '다른 컨테이너가 연동 이력을 사용 중입니다.' >&2; exit 1; }
  mkdir -p backups
  archive="backups/state-$(date +%Y%m%d-%H%M%S)-$$.tar"
  docker compose run --no-deps --rm -T --entrypoint tar bridge -C /state -cf - . > "$archive.part"
  tar -tf "$archive.part" | grep -Fx './identity' >/dev/null
  tar -tf "$archive.part" | grep -Fx './postnaru.db' >/dev/null
  mv "$archive.part" "$archive"
  echo "$archive"
)
```

백업에 성공하면 파일 경로가 나옵니다. 실패했다면 연동을 멈춘 채 원인을 확인하세요. `.part` 파일로 복원하지 마세요.

#### Docker 없이 실행하는 경우

로컬에 `postnaru` 실행 파일과 기존 `config.toml`이 있고 계정 환경 변수가 설정되어 있다면, 연동을 중지한 뒤 아래 명령으로 이력만 백업할 수 있습니다.

```sh
postnaru --config ./config.toml backup --output "$PWD/backups/state-$(date +%Y%m%d-%H%M%S)-$$"
```

새 폴더에 `postnaru.db`, `identity`, `instance.lock`이 저장됩니다. 기존 폴더에는 덮어쓰지 않습니다. 설정 파일을 `config.backup.toml`로 복사하고 복사본의 `state_dir`만 새 폴더의 절대 경로로 바꾼 뒤 `postnaru --config ./config.backup.toml status`로 확인하세요. 잠금 파일이 없는 이전 버전의 백업도 조회할 수 있습니다. 아래 Docker 복원 절차에는 위에서 만든 `.tar` 파일을 사용하세요.

### 같은 이력으로 업데이트

백업을 마친 뒤 새 버전의 소스와 기존 `.env`가 있는 폴더에서 실행하세요. **이 명령은 기존 연동을 다시 시작합니다.** 처음 설치한다면 [설치 안내](installation.md#처음-시작하기)를 따르세요.

```sh
(
  set -eu
  ./scripts/check-platform.sh
  docker compose --profile live build bridge
  docker compose run --rm --no-deps -T bridge check-config
  docker compose run --rm --no-deps -T bridge status
  POSTNARU_RESTART=unless-stopped docker compose --profile live up -d --no-build bridge
  docker compose --profile live ps bridge
)
```

첫 동기화가 끝나면 `docker compose --profile live exec bridge postnaru health`와 `docker compose --profile live exec bridge postnaru status`로 결과를 확인하세요.

### 원래 볼륨을 보존하며 복원

백업 이후 두 메일함에서 무엇이 바뀌었는지 먼저 확인하세요. 오래된 이력으로 시작하면 같은 메일을 두 번 가져올 수 있습니다.

기존 서비스는 멈춰 두세요. 경로를 물으면 직접 만든 백업 파일의 경로를 입력하세요. 아래 명령은 새 프로젝트의 빈 볼륨에 복원한 뒤 계정을 확인합니다. 연동은 시작하지 않습니다.

```sh
restore="postnaru-restore-$(date +%Y%m%d-%H%M%S)-$$"
(
  set -eu
  printf '복원할 .tar 파일 경로  › '
  IFS= read -r archive
  case "$archive" in *.tar) ;; *) exit 1 ;; esac
  test -s "$archive"
  if docker volume inspect "${restore}_state" >/dev/null 2>&1; then exit 1; fi
  docker compose -p "$restore" run --rm --no-deps -T --entrypoint tar bridge -C /state -xf - < "$archive"
  docker compose -p "$restore" run --rm --no-deps -T bridge status
  echo "복원한 프로젝트 이름 $restore"
)
```

`status`가 성공하고 이력이 맞는지 확인하세요. 복원한 이력으로 연동하려면 다음 순서를 따르세요.

1. 원래 서비스가 멈춰 있는지 확인하세요. **두 서비스를 동시에 실행하지 마세요.**
2. 같은 터미널에서 `export COMPOSE_PROJECT_NAME="$restore"`를 실행한 뒤 `./scripts/start.sh`로 시작하세요.
3. 새 터미널을 열 때마다 복원할 때 출력된 프로젝트 이름을 `COMPOSE_PROJECT_NAME`에 지정하세요.

### 컨테이너 제거

`docker compose --profile live down`은 현재 프로젝트의 컨테이너와 네트워크를 제거합니다. 이력은 남으므로 `./scripts/start.sh`로 다시 시작할 수 있습니다.

### 완전히 제거하기

**삭제해도 네이버와 Gmail에 있는 메일과 라벨은 그대로 남습니다.** 이력을 지우면 재설치할 때 같은 메일을 다시 가져올 수 있습니다. 나중에 이어서 쓸 계획이라면 [이력을 백업](#연동-이력-백업)하고 위의 컨테이너 제거까지만 진행하세요.

1. 설치 폴더에서 `docker compose --profile live ps -a`와 `docker compose --profile live config --volumes`로 대상 프로젝트와 볼륨을 확인하세요. 기본 프로젝트는 `postnaru`이고 이력 볼륨은 `postnaru_state`입니다. 다른 설치와 공유 중이라면 삭제하지 마세요.
2. **이력도 영구 삭제할 때만** `docker compose --profile live down -v`를 실행하세요. 해당 프로젝트의 컨테이너, 네트워크, 연동 이력 볼륨이 삭제됩니다.
3. `docker image ls --filter 'reference=postnaru:*'`로 이미지를 확인하세요. 다른 설치에서 쓰지 않는다면 `docker image rm postnaru:local`로 제거하세요. 직접 만든 `postnaru:rollback`이 남아 있다면 같은 방법으로 정리하세요.
4. [네이버와 Google의 앱 비밀번호 관리 화면](installation.md#앱-비밀번호-준비)에서 PostNaru 전용으로 만든 비밀번호를 각각 취소하세요.
5. 보관할 변경사항과 백업을 다른 곳으로 옮긴 뒤 설치 폴더를 삭제하세요. 숨김 파일 `.env`와 별도로 보관한 설정·백업 파일도 확인하세요.

### 기존 설정과 이력 유지

#### 설정을 다시 고를 때

연동을 멈추고 `docker compose run --rm bridge reset-onboarding`을 실행한 뒤 `./scripts/start.sh`를 여세요. 사용 가능한 메일함은 모두 선택되고 라벨은 설정 파일의 기본값으로 돌아갑니다. 기존 Gmail 메일의 읽음 반영은 꺼집니다. 가져올 범위는 `.env`의 `INITIAL_IMPORT`를 따르며, 비워 두면 **새 메일부터**가 선택됩니다.

설정을 확정하기 전에는 대기 목록과 메일별 전송·라벨·읽음 이력이 그대로 남습니다.

- **초기화 후 시작**하면 아직 보내지 않은 메일을 새 범위에 맞춰 다시 고릅니다.
- **설정 다시 선택**에서 **새 메일부터**를 유지하면 계속 선택한 메일함의 대기 목록과 마지막 확인 위치를 유지합니다. 대기 중이던 메일이 새 범위에서 빠지면 시작 전에 몇 통인지 알려 줍니다.
- **현재 안 읽은 메일 전부**에는 Gmail에 도착했는지 확인하지 못한 메일도 포함됩니다. 선택한 메일함에서 여전히 안 읽은 상태이고 원래 수신 시각과 일치해야 합니다. 도착을 확인했거나 이후 Gmail에서 삭제된 메일은 제외합니다.

#### Gmail에 이미 보낸 메일

같은 볼륨으로 재시작하면 먼저 전송 표식과 원문으로 메일을 찾습니다. IMAP으로 이전 메일을 가져올 때는 날짜 제한 없이 Gmail 전체보관함도 검색합니다. 같은 원문이 한 통이면 다시 보내지 않고 Gmail ID와 읽음 상태를 저장한 뒤 선택한 라벨을 붙입니다.

설정을 다시 고를 때 **Gmail 도착 확인이 남은 N통 포함**을 확인하고 시작한 메일은 모든 검색이 성공했는데도 찾지 못한 경우에만 한 번 더 보냅니다. 보내기 전에 네이버 원문과 수신 시각을 대조합니다. 검색에 실패하거나 후보가 여럿이거나 원문이 다르면 재전송하지 않습니다.

`once`와 터미널 없이 실행한 `run`의 JSON에서 `copied`는 새로 보낸 메일, `linked`는 Gmail에서 기존 원문을 찾아 연결한 메일, `recovered`는 이전 전송 표식으로 복구한 메일 수입니다. Docker 서비스는 `run --human`으로 실행해 한국어로 표시합니다.

#### 이전 버전에서 옮길 때

- Gmail 라벨은 연동 이력과 같은 볼륨에 저장합니다. 업데이트 후 처음 실행할 때 기존 라벨을 한 번 가져옵니다. 이전 설정에서 라벨 이름을 바꿨다면 개인 설정 파일(TOML)의 `gmail_label`에 당시 이름을 적으세요. 전송 결과를 확인 중인 메일은 전송 당시 라벨로 대조합니다.
- 예전 `./state`에 있는 이력은 새 Compose가 자동으로 가져오지 않습니다. 이전 서비스를 중지하고 원본을 보존한 뒤 계정과 연결 방식이 같은 설치에 복원하세요. Gmail API 이력과 IMAP 이력은 분리하세요. 이력이 남아 있을 때 `activate`로 복구를 시도하지 마세요.

#### 이미지 정리

운영 이미지는 `postnaru:local`입니다. 개발할 때는 `./scripts/verify.sh`와 `./scripts/container-test.sh`를 쓰세요. 전자는 빌드 캐시만 쓰고 후자는 시험이 끝나면 만든 이미지를 정리합니다.

1. 업데이트 전 버전을 남겨 두려면 빌드 전에 `docker image tag postnaru:local postnaru:rollback`을 실행하세요. 복구용 태그는 이 하나만 씁니다.
2. 새 컨테이너가 기존 이력으로 첫 동기화를 마치면 `./scripts/clean-images.sh`를 실행하세요. 이전 작업의 날짜별 태그를 정리하고, 새 이미지로 운영 중이며 Docker 상태가 `healthy`일 때만 `postnaru:rollback`을 지웁니다.
3. `docker image ls --filter 'reference=postnaru:*'`로 남은 태그를 확인하세요. 실행 중이거나 중지된 컨테이너가 쓰는 이미지, 사용자 지정 태그, 볼륨은 그대로 남습니다.

## 기존 Gmail API 설치의 인증

앱 비밀번호로 연결한다면 `authorize`는 필요 없습니다. 기존 Gmail API 사용자가 다시 인증할 때는 브라우저가 있는 컴퓨터에 `postnaru` 실행 파일을 준비하세요. `postnaru authorize --help`에서 `--client-file`(기존 OAuth 클라이언트 파일)과 `--output`(새 토큰 파일) 지정 방법을 확인하세요. 인증 응답은 `127.0.0.1`에서만 받습니다. 컨테이너 안에서 실행하면 일반적인 Docker 포트 전달로는 호스트 브라우저가 연결할 수 없습니다.

## 이전 Google Cloud 프로젝트 정리

로컬 OAuth 파일을 지워도 Google 계정에서 허용한 접근 권한은 남을 수 있습니다. 예전에 Gmail API를 썼다면 프로젝트와 계정 권한을 각각 확인하세요.

- **PostNaru 전용 프로젝트**라면 Google Cloud의 리소스 관리에서 프로젝트 ID를 대조하고 해당 행을 선택합니다. **삭제**를 누르고 확인창에 같은 프로젝트 ID를 입력한 뒤 **종료**를 누릅니다. 일반적으로 종료 후 30일 동안 프로젝트 복원을 요청할 수 있습니다. 일부 리소스는 더 일찍 삭제될 수 있습니다. [리소스 관리 콘솔](https://console.cloud.google.com/cloud-resource-manager) · [Google의 삭제·복원 안내](https://docs.cloud.google.com/resource-manager/docs/delete-restore-projects?hl=ko)
- **다른 서비스도 사용하는 프로젝트**라면 Google Auth Platform의 클라이언트 목록에서 PostNaru용 Desktop OAuth 클라이언트만 선택해 삭제합니다. [클라이언트 목록](https://console.cloud.google.com/auth/clients) · [OAuth 클라이언트 관리](https://support.google.com/cloud/answer/15549257?hl=ko)
- 이전 Gmail 접근 권한이 표시되면 Google 계정의 연결 목록에서 해당 앱을 열고 **세부정보 보기 → 액세스 권한 삭제**를 선택합니다. [Google 계정 연결 목록](https://myaccount.google.com/connections) · [연결 관리 안내](https://support.google.com/accounts/answer/13533235?hl=ko)

## 장애 대응

### 네이버에서 최신 메일을 이동한 뒤 새 메일이 오지 않을 때

가장 최근에 받은 메일을 옮기면 네이버가 다음 메일 번호를 이전보다 작게 알려 줄 때가 있습니다. v0.1.0에서는 연동 전 메일만 남았거나 사용자가 직접 메일을 옮긴 경우 해당 메일함에서 새 메일을 계속 받지 못할 수 있습니다.

**네이버 휴지통과 연동 이력을 지우지 마세요.** 두 기록이 있어야 PostNaru가 옮긴 메일을 확인할 수 있습니다.

1. 실행 중이라면 `./scripts/start.sh`로 진행 화면을 여세요. **연동 멈춤** 아래에 멈춘 메일함과 다른 메일함의 진행 여부가 나옵니다. Enter로 이유와 진단 코드를 확인하세요.
2. `docker compose --profile live exec -T bridge postnaru status`에서 `blocked_folders`가 1 이상인지 확인하세요. 중지한 상태라면 `docker compose run --rm --no-deps -T bridge status`를 쓰세요.
3. 이전 버전이라면 [백업 후 업데이트](#백업-복원-업데이트)하세요.

업데이트 후에는 옮긴 메일의 원문과 받은 시각을 대조합니다. 이전 메일을 Gmail에서 영구 삭제했더라도 네이버 원본을 확인할 수 있으면 연동을 재개합니다. Gmail에서 지운 메일은 다시 가져오지 않습니다. 대조하는 동안 메일을 옮기거나 읽음 상태를 바꾸지도 않습니다.

영구 삭제, 원문 불일치, 번호 재사용 등으로 같은 메일인지 확인하지 못하면 해당 메일함만 계속 멈춰 있습니다. 직접 옮긴 메일이 휴지통에서 새 번호를 받은 경우도 마찬가지입니다. 지원을 요청할 때는 버전과 오류 코드만 알려 주세요.

멈춘 동안 Gmail에서 읽은 메일은 **네이버 읽음 반영 대기**에 표시됩니다. 연동을 재개할 때도 Gmail에서 읽은 상태이고 네이버 원본이 일치해야 읽음으로 바뀝니다. **네이버도 휴지통으로 이동**을 골랐어도 그사이 Gmail 휴지통에서 복원한 메일은 네이버에서 옮기지 않습니다.

### 상태와 오류별 대응

#### 로그인과 연결

| 오류 코드 | 확인할 내용 |
| --- | --- |
| `gmail-authentication` | `.env`의 `GMAIL_EMAIL`과 Google 앱 비밀번호를 확인하세요. |
| `naver-authentication` | 네이버에서 IMAP을 켰는지, `.env`의 `NAVER_EMAIL`과 네이버 앱 비밀번호가 맞는지 확인하세요. |
| `naver-folder-not-receiving`, `naver-folder-unavailable` | `NAVER_EXTRA_FOLDERS`에는 IMAP에서 메일을 받을 수 있는 개인 메일함만 남기세요. |
| `authentication`, `permission` | 해당 계정의 IMAP 설정과 앱 비밀번호를 확인하세요. 설정을 바꿨다면 새 컨테이너에서 실행하세요. |
| `gmail-label-invalid` | 영문, 숫자, 하이픈, 밑줄로 이름을 지으세요. 시작 화면에서 **라벨 끄기**를 선택하거나 중지한 뒤 `docker compose run --rm bridge label --off`를 실행해도 됩니다. |
| `account-or-transport-changed`, `account-or-label-changed` | 이력을 처음 만들 때 쓴 두 계정과 연결 방식을 확인하세요. 구형 볼륨이라면 당시 라벨 이름도 확인하세요. |
| `rate-limit`, `provider-transient`, `network` | 다음 시도까지 남은 시간, 조회 간격과 메일 수를 확인하세요. 서버가 보낸 오류 본문은 로그에 저장하지 않습니다. |
| `gmail-imap-capability-unconfirmed` | Gmail에 다시 연결했지만 메일 ID와 라벨 기능을 지원하는지 확인하지 못했습니다. |
| `gmail-imap-extension-missing` | Gmail에서 받은 기능 목록에 메일 ID와 라벨 처리에 필요한 `X-GM-EXT-1`이 없습니다. |
| `capacity`, `storage-full` | Gmail, 컴퓨터, Docker에 남은 공간을 각각 확인하세요. 다른 데이터는 자동으로 지우지 않습니다. |

#### Gmail에 가져올 메일

| 상태 또는 오류 | 의미와 다음 동작 |
| --- | --- |
| `gmail-append-rejected`, `gmail-append-not-sent` | Gmail이 저장을 거절했거나 본문을 보내기 전에 작업이 끊겼습니다. 자동으로 전송을 재시도합니다. |
| `ambiguous-arrival`, `non-crlf-mime`, `reserved-header-present` | 수신 시각이나 원문 형식 때문에 건너뛰었습니다. [한 통씩 복구](#메일-한-통-복구)하면 Gmail에 원문 파일로 저장합니다. |
| `file_saved` | Gmail에 원문 파일을 저장했습니다. 이 메일의 읽음과 휴지통 이동은 네이버에 반영하지 않습니다. |
| `in_flight` | 보낸 메일이 Gmail에 도착했는지 확인 중입니다. 이전 전송 표식을 찾고, IMAP으로 과거 메일을 가져올 때는 기존 Gmail 원문도 비교합니다. |
| `marker_only` | 도착을 확인하지 못한 메일이 이번에 고른 범위에서 빠졌습니다. 이전 전송 표식만 계속 조회합니다. |
| `linking`, `existing-link-unavailable` | 원문이 같은 Gmail 메일의 ID를 저장했습니다. 다음 시도에 ID와 원문을 다시 확인하고 라벨을 붙입니다. |
| `existing-original-mismatch` | Message-ID는 같지만 원문이 다릅니다. |
| `existing-multiple-matches` | 같은 Message-ID를 가진 메일이 여러 통이라 한 통을 고를 수 없습니다. |
| `existing-already-linked` | 이 Gmail 메일은 이미 다른 네이버 원본과 연결돼 있습니다. |
| `existing-mail-in-spam-or-trash` | Gmail 스팸함이나 휴지통에 같은 Message-ID를 가진 메일이 있어 건너뛰었습니다. |
| `retry_requested` | 사용자가 복구를 선택한 메일입니다. Gmail 조회가 끝나고 이전 전송을 찾지 못해야 보냅니다. |

#### 네이버 원본과 메일함

| 상태 또는 오류 | 의미와 다음 동작 |
| --- | --- |
| 네이버 읽음 반영 대기 / 휴지통 이동 대기 (`pending`) | 아직 변경 요청을 보내지 않았습니다. 연결이 복구되면 같은 Gmail 메일의 현재 상태와 네이버 원본을 대조해 자동으로 시도합니다. |
| `mapping-unavailable` | 두 계정에서 어떤 메일이 서로 연결됐는지 확인할 수 없습니다. 양쪽에서 위치와 읽음 상태를 확인하세요. 이전에 멈춘 읽음·이동 요청은 자동으로 실행하지 않습니다. 현재 연동하는 메일에 이런 요청이 남으면 `health`가 실패합니다. |
| 네이버 반영 확인 필요 (`held` 또는 `uncertain`) | 휴지통 이동 결과는 자동 조회하거나 진행 화면에서 `R`로 확인합니다. 읽음 요청에 대한 응답이 끊기면 같은 원본이 네이버에서 읽음인지 다시 확인합니다. |
| `uidnext-regressed` | 최근 메일 번호가 작아졌습니다. 위의 안내대로 휴지통과 이력을 보존하세요. |
| `uidvalidity-changed`, `source-uid-reused` | 메일함 식별 값이 바뀌었거나 이전 메일 번호가 재사용되어 해당 메일함을 중지했습니다. 이력을 지우거나 임의로 차단을 해제하지 마세요. |
| `trash-preview-changed`, `trash-no-longer-eligible` | 미리보기 뒤 메일을 복원했거나 상태가 바뀌어 제외했습니다. 필요하면 설정에서 다시 미리보세요. |
| `initial-list-incomplete` | 처음 가져올 메일 목록이 불완전해 이번 설정을 저장하지 않았습니다. 잠시 뒤 설정을 다시 시작하세요. |
| `seen-not-permanent`, `naver-trash-unavailable` | 네이버가 읽음 저장을 허용하지 않거나 휴지통 이동 기능을 확인할 수 없습니다. 변경 요청을 보내기 전이라면 Gmail의 현재 상태와 네이버 원본을 대조한 뒤 재시도합니다. 복구될 때까지 `health`는 실패합니다. 이전 버전에서 이미 보류한 작업은 자동 실행하지 않습니다. |
| `trash-write-uncertain` | 휴지통 이동 요청을 보냈지만 결과를 확인하지 못했습니다. 다시 옮기지 않고 원래 메일함과 휴지통을 조회합니다. |
| `source-missing`, `source-content-changed` | 읽음 표시 전에 네이버 원본이 사라진 것을 확인하면 요청을 종료합니다. 원문이나 수신 시각이 달라졌거나 변경 결과를 모르면 확인이 필요합니다. |
| `incomplete-source-body` | 네이버가 알려 준 크기(`RFC822.SIZE`)와 받은 데이터 크기가 다릅니다. 불완전한 메일은 복사하지 않고 다음에 다시 받습니다. |
| `imap-missing-uid-metadata` | 서버가 UIDVALIDITY나 UIDNEXT를 보내지 않았거나 UIDNEXT가 0입니다. 서버가 UIDVALIDITY를 0으로 명시한 경우는 지원합니다. |

#### Gmail 원문과 라벨

| 상태 또는 오류 | 의미와 다음 동작 |
| --- | --- |
| `copy-content-unverified` | Gmail에서 전송 표식과 원문을 함께 확인하지 못했습니다. 이전 메일은 다음 IMAP 조회에서 원문이 정확히 일치하면 연결합니다. |
| `copy-label-unverified` | Gmail에서 메일을 찾았지만 라벨이 붙었는지 확인하지 못했습니다. 이 메일만 **자동 재확인**에 남습니다. 선택 범위에서 전송 표식과 원문이 일치하는 한 통을 찾으면 ID를 저장하고 라벨을 붙입니다. |
| `label_pending` | 다음 시도에 Gmail 전체보관함에서 같은 메일에 전송 당시 라벨을 붙입니다. 보관한 메일은 받은편지함으로 되돌리지 않습니다. 라벨을 지웠거나 메일이 전체보관함을 떠났다면 확인한 Gmail ID로 연결을 마칩니다. |

#### 연동 이력

| 오류 코드 | 확인할 내용 |
| --- | --- |
| `state-missing-restore-required`, `state-corrupt`, `activation-incomplete` | 이력 폴더를 그대로 두고 백업과 마지막으로 저장한 시작점을 확인하세요. 자동으로 초기화하지 않습니다. |
| `instance-locked` | 다른 작업이 실행 중입니다. 잠금 파일을 지우지 마세요. |

**건너뛴 메일은 서비스를 재시작해도 자동으로 다시 가져오지 않습니다.** [복구할 수 있는 경우](#메일-한-통-복구)를 먼저 확인하세요. DB를 직접 수정하거나 삭제하지 마세요. 다른 메일과 메일함은 계속 처리할 수 있습니다.

이전 실계정 시험과 현재 IMAP 방식의 검증 범위는 별도로 기록했습니다. [검증 기록](verification.md)
