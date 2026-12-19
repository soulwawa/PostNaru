# AI용 설치 지침

[README의 설치 요청](../README.md#ai에게-설치-맡기기)을 받으면 **두 계정의 연결을 확인한 뒤 멈추세요.** 사용자가 직접 메일함을 고르고 연동을 시작합니다.

## 1. 기존 설치 확인

이미 클론한 PostNaru 폴더가 있으면 그대로 사용하세요. 없을 때만 `git clone https://github.com/soulwawa/PostNaru.git`을 실행하세요. 이후 명령은 모두 저장소 루트에서 실행합니다.

```sh
pwd
./scripts/check-platform.sh
docker compose version
docker buildx version
docker ps -a --filter label=com.docker.compose.project=postnaru --filter label=com.docker.compose.service=bridge --format '{{.Names}} {{.Status}}'
docker volume ls --filter 'name=^postnaru_state$' --format '{{.Name}}'
```

- Docker 엔진, Compose, Buildx 중 하나라도 작동하지 않거나 플랫폼 검사가 실패하면 설치를 멈추고 [실행 환경](installation.md#실행-환경)을 안내하세요.
- 기본 설정에서는 다른 폴더에 클론해도 같은 Docker 볼륨을 씁니다. 사용자가 프로젝트 이름이나 Compose 파일을 바꿨다면 실제 경로와 볼륨을 먼저 확인하세요.
- 기존 서비스가 있으면 이름과 실행 상태를 알려 주세요. 설정과 이미지, 연동 이력은 그대로 두세요. 오류가 나도 볼륨을 삭제하지 마세요. [버전 업데이트](operations.md#같은-이력으로-업데이트)는 별도 요청이 있을 때만 진행하세요.

## 2. 설정 파일과 이미지 준비

처음 설치하거나 같은 버전을 다시 설치할 때 사용하세요. 이미 있는 `.env`와 `postnaru:local` 이미지는 그대로 씁니다.

```sh
(
  set -e
  ./scripts/check-platform.sh
  test -e .env || (umask 077 && cp -n .env.example .env)
  docker compose --profile live config --quiet
  if ! docker image inspect postnaru:local >/dev/null 2>&1; then
    docker compose --profile live build bridge
  fi
)
```

사용자에게 `.env`의 전체 경로와 [앱 비밀번호 입력 방법](installation.md#앱-비밀번호-준비)을 알려 주세요. **사용자가 저장했다고 알려 준 뒤에만** 연결을 확인하세요.

채팅으로 비밀번호를 요청하지 마세요. `.env`를 열거나 셸에서 실행하지 마세요. 환경 변수나 컨테이너 설정에 비밀번호가 들어 있으므로 출력하지 마세요.

## 3. 연결 확인 후 종료

```sh
docker compose run --rm --no-deps -T bridge check-config &&
  docker compose run --rm --no-deps -T bridge check
```

| 응답 | 확인한 내용 |
| --- | --- |
| `"config":"valid"` | 설정과 계정 정보의 형식이 올바릅니다. 아직 로그인은 확인하지 않았습니다. |
| `"read_only_check":"passed"` | 두 메일 서버에 로그인해 조회했습니다. 연동 이력이 있으면 계정과 연결 방식도 대조했습니다. |

이 검사는 메일이나 라벨, 읽음 상태를 바꾸지 않으며 쓰기 권한도 확인하지 않습니다. `initial_total`은 처음 설치할 때 가져올 예상 통수입니다. 기존 설치에서 대기 중인 메일 수와 구분하세요.

- **실패한 경우** 어느 쪽에서 문제가 생겼는지, 오류 코드와 [확인할 설정](faq.md#로그인이-거부되면-어떻게-하나요)을 알려 주세요. 계정이 이력과 다르거나 이력이 손상된 경우에는 볼륨을 보존하고 [오류별 대응](operations.md#상태와-오류별-대응)을 따르세요.
- **성공한 경우** 검사 결과와 설치 폴더 경로를 알려 주세요. 사용자가 터미널에서 그 폴더로 이동해 `./scripts/start.sh`를 실행하도록 안내하세요.

**여기서 멈추세요.** `./scripts/start.sh`와 `docker compose up`, PostNaru의 `activate`·`once`·`run`은 실행하지 마세요. 이전에 쓰던 설치에서는 연동이 바로 재개될 수 있습니다. `recover`로 메일을 다시 보내도록 예약하거나 기존 이력을 삭제하지 마세요.
