# AI용 설치 지침

사용자가 [README의 설치 요청](../README.md#ai에게-설치-맡기기)을 보냈을 때 적용합니다. **설치 준비와 읽기 전용 연결 확인까지만** 진행하세요. 메일함 선택과 연동 시작은 사용자가 직접 합니다.

## 1. 기존 설치 확인

열린 저장소가 PostNaru라면 그 폴더를 사용하세요. 이미 클론한 폴더가 있는지 확인하고, 없을 때만 `git clone https://github.com/soulwawa/PostNaru.git`을 실행하세요. 아래 명령은 모두 저장소 루트에서 실행합니다.

```sh
pwd
./scripts/check-platform.sh
docker compose version
docker buildx version
docker ps -a --filter label=com.docker.compose.project=postnaru --filter label=com.docker.compose.service=bridge --format '{{.Names}} {{.Status}}'
docker volume ls --filter 'name=^postnaru_state$' --format '{{.Name}}'
```

- Docker 엔진, Compose, Buildx 중 하나라도 사용할 수 없거나 플랫폼 검사가 실패하면 [실행 환경](installation.md#실행-환경)을 안내하고 설치를 멈추세요.
- 위 조회는 기본 프로젝트 기준입니다. 별도 프로젝트 이름이나 Compose 파일을 사용 중이면 해당 설치의 경로와 볼륨을 먼저 확인하세요. 다른 폴더에 클론해도 기본 볼륨은 같습니다.
- 기존 서비스가 있다면 이름과 실행 상태를 알려 주세요. 기존 설정, 이미지와 연동 이력을 보존하세요. 재설치나 오류 해결을 위해 볼륨을 삭제하지 마세요. 버전 교체는 [업데이트 작업](operations.md#같은-이력으로-업데이트)으로 구분하고 설치 준비 중에는 실행하지 마세요.

## 2. 설정 파일과 이미지 준비

새 설치 또는 같은 버전의 재설치에서 실행합니다. 기존 `.env`와 `postnaru:local` 이미지는 재사용합니다.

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

사용자에게 `.env`의 절대 경로와 [앱 비밀번호 준비 및 입력 방법](installation.md#앱-비밀번호-준비)을 알려 주고 **저장했다는 답을 기다리세요.** 이미 입력을 마쳤다고 알려왔다면 다음 단계로 진행하세요.

비밀번호를 채팅으로 받지 마세요. `.env`를 열거나 셸에서 실행하지 마세요. 환경 변수, 컨테이너 설정, 비밀번호가 포함된 출력은 표시하지 마세요.

## 3. 연결 확인 후 종료

```sh
docker compose run --rm --no-deps -T bridge check-config &&
  docker compose run --rm --no-deps -T bridge check
```

| 응답 | 확인한 내용 |
| --- | --- |
| `"config":"valid"` | 로컬 설정과 두 계정의 입력 형식이 유효함 |
| `"read_only_check":"passed"` | 두 메일 서버에 로그인해 조회함. 기존 이력이 있으면 계정과 연결 방식도 대조함 |

메일, 라벨, 읽음 상태를 변경하지 않습니다. 쓰기 권한은 검사하지 않습니다. `initial_total`은 새 설치 기준 예상 통수입니다. 기존 설치의 처리 대기 통수로 안내하지 마세요.

- 실패하면 해당 계정, 오류 코드와 [확인할 설정](faq.md#로그인이-거부되면-어떻게-하나요)만 안내하세요. 이력 불일치나 손상이 의심되면 볼륨을 보존하고 [오류별 대응](operations.md#상태와-오류별-대응)을 따르세요.
- 성공하면 확인 결과와 폴더 경로를 알려 주고, 사용자가 **자기 터미널에서** 해당 폴더로 이동해 `./scripts/start.sh`를 실행하도록 안내하세요.

**여기서 멈추세요.** 설치 검사 중 `./scripts/start.sh`, `docker compose up`이나 PostNaru의 `activate`·`once`·`run` 명령을 실행하지 마세요. 이미 활성화된 설치는 별도 확인 없이 연동이 재개될 수 있습니다.
