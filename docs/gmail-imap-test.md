# Gmail IMAP 시험

먼저 [`.env`에 두 계정의 주소와 앱 비밀번호](installation.md#계정-입력)를 입력하세요. Google 앱 비밀번호는 네 글자씩 띄어 쓴 그대로 붙여넣어도 됩니다.

## 새 메일 최대 3통으로 시험하기

**네이버에 빈 시험용 폴더를 만드세요.** 아래 명령이 시험용 라벨 이름을 정합니다. `--max-copies`는 시험 메일을 구별하지 못합니다. 받은메일함에서 시험하면 그사이 도착한 개인 메일까지 가져올 수 있습니다.

1. `config.example.toml`을 비공개 파일 `config.trial.toml`로 복사하세요. `folders = ["PostNaruTrial"]`처럼 시험 폴더 하나만 지정하고 `smart_folders = false`로 설정하세요. 계정 정보는 `.env`에서 읽습니다.
2. 아직 이미지가 없다면 설치 폴더에서 `docker compose --profile live build bridge`를 실행하세요. 아래 명령은 매번 새 Compose 프로젝트에 시험용 설정을 저장합니다. 마지막 정리까지 같은 터미널을 쓰세요. `check`가 통과하면 시험 폴더와 **새 메일부터**를 고르세요. 예상 통수가 **0통**인지 확인하고 **이 설정으로 시작**을 선택하세요. 이 단계에서는 상시 연동이 켜지지 않습니다.

```sh
trial_project="postnaru-trial-$(date +%Y%m%d%H%M%S)-$$"
trial() {
  docker compose -p "$trial_project" run --rm \
    -e INITIAL_IMPORT= -e NAVER_EXTRA_FOLDERS='[]' \
    -v "$PWD/config.trial.toml:/etc/postnaru/config.toml:ro" bridge "$@"
}
trial check && trial activate --interactive && trial label "$trial_project"
```

3. 시작점을 저장한 뒤 최소 1초가 지나면 시험 폴더에 새 메일을 최대 3통 넣으세요. 모두 안 읽은 상태로 두세요. 수신 시각과 복사 시각을 구분할 수 있도록 1분 이상 기다렸다가 `trial once --max-copies 3`을 실행하세요.
4. Gmail의 시험 라벨에서 메일과 첨부파일을 확인하세요. 양쪽 IMAP의 `INTERNALDATE`를 같은 시간대로 바꿔 초 단위까지 비교하세요. 원문의 `Date`는 발송 시각입니다. Gmail에서 본문을 열면 읽음으로 바뀔 수 있습니다.
5. Gmail에서 한 통만 읽고 같은 명령을 다시 실행하세요. 네이버에서도 그 한 통만 읽음으로 바뀌어야 합니다. 한 번 더 실행해 추가 복사와 읽음 요청이 모두 0건인지 확인하세요.

### 시험 후 정리

- 두 계정에서 이번에 만든 시험 메일만 삭제하세요. Gmail 라벨만 지우면 메일은 남습니다.
- 시험용 Gmail 라벨과 새로 만든 빈 네이버 폴더를 지우세요.
- 시험 이력도 지우려면 같은 터미널에서 `docker compose -p "${trial_project:?}" --profile live down -v`를 실행하세요. 이 명령은 이번 시험 프로젝트의 볼륨을 삭제합니다.

개발자용 [INBOX 전용 시험](../tests/inbox_canary.rs)은 운영 이미지에 포함되지 않습니다. 별도 볼륨의 시작점과 시험 전용 라벨, `/run/canary/config.toml`과 `/run/canary/scope.json`이 필요합니다. 시험 목록에 등록한 UID·원문 해시·서버 수신 시각이 일치하는 메일만 허용합니다. 일반 설치에서는 위의 빈 폴더로 시험하세요.

## IMAP에서 확인할 한계

- 앱 비밀번호는 Gmail API처럼 작업별 권한을 좁힐 수 없습니다. 2단계 인증이 필요하며, 일부 조직 계정과 고급 보호 계정에서 발급이 제한됩니다. Google 계정 비밀번호를 바꾸면 앱 비밀번호도 취소됩니다. [Google 안내](https://support.google.com/accounts/answer/185833?hl=ko)
- 시험 라벨에는 영문·숫자·`-`·`_`를 사용할 수 있습니다. IMAP 특수 폴더는 이름 대신 `LIST` 속성으로 식별합니다.
- Gmail에서 폴더를 옮기는 도중 Gmail ID로 메일을 찾지 못하면 읽음 추적이 끝날 수 있습니다.

### 라벨이 바로 붙지 않을 때

새 메일을 보낸 뒤 Gmail에서 새로 발급한 UID 중 작업 표식과 원문이 모두 일치하는 메일을 찾아 라벨을 붙입니다. 메일은 도착했는데 라벨이 보이지 않으면 진행 화면의 **자동 재확인**을 확인하세요.

PostNaru는 전체보관함에서 같은 메일 한 통을 확인한 뒤 전송 당시의 라벨을 붙입니다. 그사이 보관한 메일을 받은편지함으로 돌려놓거나 삭제한 라벨을 다시 만들지는 않습니다.

과거 메일은 Gmail에 이미 같은 원문이 한 통 있으면 그 메일에 라벨을 붙입니다. **네이버에도 읽음 표시**를 켰다면 Gmail에서 이미 읽은 메일이 네이버에서도 읽음으로 바뀌었는지 확인하세요.

실제 계정의 전용 폴더에서 메일 2통의 원문과 첨부파일이 그대로였고 반복 실행해도 중복이 없었습니다. 대량 처리 시간과 장기 운영은 아직 검증하지 않았습니다. [검증 기록](verification.md) · [Gmail IMAP 확장](https://developers.google.com/workspace/gmail/imap/imap-extensions)
