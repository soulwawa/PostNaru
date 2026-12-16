# Gmail IMAP 시험

클론 후에는 저장소 루트의 `.env` 한 곳에 네이버와 Gmail의 주소·앱 비밀번호를 입력합니다. Google 비밀번호는 네 글자씩 띄운 그대로 붙여넣으면 됩니다. [네 항목과 연결 검사](../README.md#클론-후-설정하기)

## 나중에 새 메일 최대 3건으로 직접 시험하기

실제 계정에 쓰기 전에 빈 네이버 전용 폴더와 사용하지 않은 Gmail 라벨 이름을 정합니다. 시험 중 전용 폴더에는 새로 만든 시험 메일만 넣습니다. `--max-copies`는 시도 건수만 제한하므로 일반 INBOX에서 이 절차를 사용하면 다른 새 메일도 복사될 수 있습니다.

1. `config.example.toml`을 비공개 파일 `config.trial.toml`로 복사합니다. `folders = ["PostNaruTrial"]`처럼 빈 전용 폴더 이름 하나를 적고 `smart_folders = false`로 설정합니다. 계정과 비밀번호는 그대로 `.env`에서 읽습니다.
2. 아래 명령을 같은 셸에서 실행합니다. 시험마다 고유한 Compose 프로젝트와 Gmail 라벨을 사용합니다. `check`가 통과하면 터미널에서 전용 폴더 한 곳과 **새 메일부터**를 선택하세요. 가져올 메일이 0통인지 확인하고 **이 설정으로 시작**을 선택합니다. 여기서는 시험용 볼륨에 시작점만 저장하며 상시 연동은 켜지지 않습니다.

```sh
trial_project="postnaru-trial-$(date +%Y%m%d%H%M%S)-$$"
trial() {
  docker compose -p "$trial_project" run --rm \
    -e INITIAL_IMPORT= -e NAVER_EXTRA_FOLDERS='[]' \
    -v "$PWD/config.trial.toml:/etc/postnaru/config.toml:ro" bridge "$@"
}
trial check && trial activate --interactive && trial label "$trial_project"
```

3. 기준 설정 다음 초부터, 처음에 안 읽음인 새 시험 메일을 최대 3건 전용 폴더에 넣습니다. 수신 시각과 가져온 시각을 구별할 수 있도록 1분 이상 지난 뒤 `trial once --max-copies 3`을 실행합니다. Gmail에서 전용 라벨의 복사본과 첨부를 대조합니다. 양쪽 IMAP에서 같은 시험 메일의 `INTERNALDATE`를 조회해 시간대를 맞춘 뒤 초까지 일치하는지 확인합니다. 원문의 `Date`는 발송 시각입니다. Gmail에서 본문을 열면 읽음이 될 수 있습니다.
4. Gmail에서 지정한 한 건만 읽고 같은 명령을 반복합니다. 네이버에서는 그 메일만 읽음으로 바뀌어야 합니다. 한 번 더 실행해 추가 복사·읽음 쓰기가 0인지 확인합니다.
5. 양쪽에서 이번에 만든 메일을 삭제하고 Gmail 시험 라벨과 새로 만든 빈 네이버 시험 폴더를 정리합니다. 라벨 삭제만으로는 Gmail 메시지가 없어지지 않습니다. 시험 기록까지 지울 때는 시험을 종료한 같은 셸에서 `docker compose -p "${trial_project:?}" --profile live down -v`로 이번 시험 볼륨만 지웁니다.

실제 INBOX의 `UIDVALIDITY=0` 환경을 시험할 때는 `folders = ["INBOX"]`, `smart_folders = false`로 제한하고 새 UID·원문 해시·서버 수신 시각을 모두 대조하는 전용 허용 목록을 사용합니다. [INBOX 제한 시험](../tests/inbox_canary.rs)

## IMAP에서 확인할 한계

- 앱 비밀번호는 Gmail API처럼 작업별 권한을 좁힐 수 없습니다. 2단계 인증이 필요하며, 일부 조직 계정과 고급 보호 계정에서 발급이 제한됩니다. Google 계정 비밀번호를 바꾸면 앱 비밀번호도 취소됩니다. [Google 안내](https://support.google.com/accounts/answer/185833?hl=ko)
- 시험 라벨에는 영문·숫자·`-`·`_`를 사용할 수 있습니다. IMAP 특수 폴더는 이름 대신 `LIST` 속성으로 식별합니다.
- 새 메일을 시험할 때는 Gmail 추가 직후 새 UID 범위에서 작업 표식과 원문을 확인한 뒤 라벨을 붙입니다. 메일이 도착했어도 지정한 라벨을 확인하지 못하면 **자동 재확인**에 표시됩니다. 전송 표식과 원문이 일치하는 한 통을 찾으면 전체보관함에서 같은 메일을 확인해 당시 라벨을 붙입니다. 이 사이에 보관한 메일은 보관 상태를 유지하고, 삭제한 라벨은 다시 만들지 않습니다. 과거 메일 가져오기를 선택하면 Gmail에 먼저 도착한 메일도 대조합니다. 원문이 일치하는 유일한 메시지에 선택한 라벨을 붙입니다. 시작 확인에서 기존 Gmail 읽음 반영을 켰다면 연결 후 해당 네이버 원본의 읽음도 확인하세요.
- Gmail ID로 읽음 상태를 조회합니다. 폴더 이동 중 일시적으로 조회되지 않으면 추적이 종료될 수 있습니다. 전용 폴더의 실계정 시험에서는 2건의 원문·첨부 보존과 반복 실행 후 중복 0건을 확인했습니다. 대량 처리 시간과 장기 운영은 검증 전입니다. [검증 기록](verification.md) · [Gmail IMAP 확장](https://developers.google.com/workspace/gmail/imap/imap-extensions)
