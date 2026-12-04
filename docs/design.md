# 설계와 구현 결정

새 설치는 양쪽 계정에 IMAP 앱 비밀번호로 연결한다. 네이버 전용 폴더에서 Gmail 복사와 읽음 반영을 시험했다. 네이버 실제 INBOX에서는 Gmail IMAP 경로의 읽기 전용 점검과 이전 Gmail API 경로의 제한된 복사·읽음 시험을 마쳤다. 장기 운영은 검증 전이다. [검증 기록](verification.md)

## 확정 계약과 기본값

- 네이버 한 계정 → Gmail 한 계정, 60초 폴링, 주기당 최대 25건. 첫 실행에서는 받은메일함과 네이버 IMAP에 노출된 청구·결제, 프로모션, SNS, 카페 중에서 연동할 메일함을 고른다. 개인 메일함은 `NAVER_EXTRA_FOLDERS`로 후보에 추가한다.
- 새로 추가하는 Gmail 메일은 네이버 원본의 읽음 상태를 따른다. 기본 라벨은 `PostNaru`이며 시작 확인 화면에서 끌 수 있다. 연동 후 Gmail에서 새로 읽은 메일은 네이버 원본에도 읽음을 표시한다. 과거 메일을 가져올 때는 기존 Gmail 메일에서 확인한 읽음도 처음 연결할 때 반영할지 선택할 수 있다. 기본값은 꺼짐이다.
- 삭제·별표·폴더 구조·발신·AI 런타임·GUI는 구현 범위에서 제외한다.

## 선택

기본 이미지는 `gmail_transport = "imap"` 설정을 사용한다. Compose가 `.env`에서 두 계정의 주소·앱 비밀번호를 전달한다. 기존 파일 기반 API 설정에서 전송 방식을 생략했을 때의 동작과 상태 결합은 보존한다. Gmail IMAP 구현은 기존 `Destination`과 엔진을 사용하며 Gmail 확장과 특수 폴더 속성은 async-imap으로 처리한다.

IMAP은 앱 비밀번호로 로그인하며 OAuth JSON을 읽지 않는다. 계정은 IMAP LOGIN으로 확인하고 OAuth profile 주소를 조회하지 않는다. DB binding에는 `gmail-imap`을 넣어 기존 `gmail-api` 상태의 암묵적 재사용을 거부한다. 새 메일은 INBOX APPEND 뒤 같은 세션에서 작업 표식·원문 해시를 검증하고 라벨을 요청한 경우 그 UID에만 추가한다. 일반 동기화는 응답이 유실되면 복구 조회로 전환한다. 전송 시점에 요청한 라벨을 확인하지 못한 메일은 재확인 대상으로 남긴다. 조회는 전체보관함/스팸/휴지통에서 영구 Gmail 메시지 ID를 찾고, 추가 직전·직후의 UIDNEXT 범위를 원문으로 확인하고, 복구는 최근 수신 후보의 전송 표식을 먼저 조회하고 일치하는 후보의 원문을 검증한다. 사용자 정의 헤더 검색에는 의존하지 않는다. 미완료 전송의 표식과 원문이 일치하는 메시지가 한 통이고 라벨만 빠졌다면 Gmail 메시지 ID와 당시 라벨을 `label_pending`으로 저장한다. 다음 시도에는 받은편지함의 같은 ID, 전송 표식과 원문 해시를 다시 확인한 후 그 메일에만 기존 라벨을 붙인다. 전체보관함으로 이동한 메일, 스팸·휴지통 메일, 삭제된 라벨은 복원하지 않는다. 범위 밖의 `marker_only` 확인은 읽기 전용이다. 특수 폴더 미노출은 중단한다. [시험 방법과 한계](gmail-imap-test.md).

기존 설정의 기본 전송 방식은 Gmail API다. IMAP의 전체 메일 권한보다 좁은 `gmail.insert`, `gmail.readonly`, `gmail.labels`의 조합을 요청한다. insert는 추가, readonly는 profile/list/get 및 원문 검증, labels는 전용 라벨 생성에 필요하다. `gmail.insert`만으로 조회·라벨 생성이 가능하다고 가정하지 않는다. 메시지별 Gmail ID만 저장하고 thread ID는 사용하지 않는다. 변경 이력의 만료·복구 복잡도 대신 관리 메시지 ID의 현재 상태를 폴링한다. 주기 사이의 왕복 변경은 관측할 수 없다.

네이버는 TLS 검증을 하는 `imap.naver.com:993`, 공식 IMAP와 애플리케이션 비밀번호를 사용한다. async-imap 0.12를 재사용하고, 프로토콜·MIME 파서를 새로 만들지 않는다. 원문은 BODY.PEEK[]로 읽고, 쓰기 명령은 검증 후 UID STORE +FLAGS.SILENT (\\Seen) 하나로 제한한다.

## 신규 경계와 작업 상태

첫 실행 메뉴는 메일함별 안 읽은 통수를 읽기 전용으로 조회한다. 사용자가 선택한 메일함마다 EXAMINE 응답의 UIDVALIDITY와 UIDNEXT를 확인한다. 기본 범위는 시작 이후 도착하는 메일이다. 과거 메일을 선택하면 경계 미만의 UID·플래그·INTERNALDATE를 조회하고 삭제 표시된 메일은 제외한다. `unread`는 조회 때 안 읽은 메일만 고르고, 최근 N통은 선택한 모든 메일함을 합쳐 수신 시각 순으로 N통을 고른다. 기간은 수신 시각으로 양 끝을 포함한다.

최종 시작 입력 후에는 현재 경계에서 다시 집계한다. 메일함별 예상 통수나 UIDVALIDITY가 달라지거나 UIDNEXT가 후퇴하면 트랜잭션을 롤백하고 새 미리보기에 대한 시작 입력을 기다린다. 확정한 메일함과 범위, 선택한 UID와 수신 시각, 폴더 경계와 활성화 완료 표식을 한 트랜잭션으로 저장한다. 이후에는 같은 상태 볼륨의 메일함과 이력으로 재개한다. `add-folder`로 추가한 폴더는 추가 시점부터 수집한다. 별도 `check`는 설정 기본값으로 새 설치의 예상 통수를 계산한다.

실제 네이버에서 관측한 UIDVALIDITY 0은 다른 값으로 치환하지 않고 보존한다. 누락된 UIDVALIDITY를 0으로 간주하지 않으며 UIDNEXT는 여전히 양수여야 한다. 0을 포함한 epoch 값 변경은 폴더를 동결한다. 발견 커서와 별도로 관측한 UIDNEXT 최댓값을 기존 SQLite `meta`에 저장하여, 미처리 구간이 남거나 재시작한 뒤에도 최댓값 아래로 후퇴하면 동결한다. 해당 주기의 메일함 조회·검증이 실패하면 새 복사와 읽음 쓰기를 유예하고, 쓰기 없는 목적지 복구 조회만 허용한다.

UIDVALIDITY 0은 메일함 재생성 감지의 신뢰 근거로 삼지 않는다. 복사 준비 때 저장한 원문 해시와 INTERNALDATE를 재시도와 읽음 쓰기 직전에 모두 비교한다. 같은 원문을 다시 수신해 동일 UID가 배정돼도 수신 시각이 다르면 보류한다. 다만 서버가 UID·원문·INTERNALDATE를 전부 동일하게 재사용하고 UIDNEXT 후퇴도 관측되지 않으면 IMAP 관측값만으로 구별할 수 없다. 이 경우까지 재생성 감지를 보장하지 않으며, 의도적인 메일함 복원/재삽입 후에는 기존 대응 관계로 자동 재개하지 않는다.

서버 INTERNALDATE가 활성화 시각과 같거나 이전인 새 UID는 이동된 과거 메일일 수 있어 보류한다. 초 단위 경계에서 실제 새 메일도 보류될 수 있다. Date 헤더를 신규 판단에 쓰지 않는다. 같은 원문 해시와 INTERNALDATE가 이미 다른 UID에 있으면 이동/반복 수신이 모호하므로 보류 기록을 남긴다. 해시 또는 Message-ID만으로 정상 반복 수신을 삭제하거나 기존 Gmail 메일을 연결하지 않는다. 서버가 과거 메일을 이동하며 INTERNALDATE까지 현재로 재작성하면 표준 IMAP만으로 새 수신과 구별할 수 없다는 한계가 있다. 경계 이전 수신을 현재 시각으로 재작성하는 수동 업로드/재삽입은 운영 중 피해야 한다.

메일함 전체 메시지가 500건 이하이면 발견 커서부터 관측한 UIDNEXT 직전까지 한 번에 검색한다. UID 사이에 큰 공백이 있어도 그 범위에 속한 메일만 반환된다. 더 큰 메일함은 한 주기에 UID 번호를 최대 500개씩 조회한다. UID 발견과 큐 등록·커서 전진을 같은 SQLite 트랜잭션으로 처리한다. 원격 복사 전에 operation UUID·해시·초기 읽음과 작업 의도를 FULL 동기화로 저장한다. 원문은 메모리에만 두고 재시도 시 원본에서 다시 읽는다.

복사에는 `X-PostNaru-Operation` 헤더 한 줄만 앞에 추가한다. 원본 바이트는 재직렬화하지 않는다. Gmail의 성공 응답 뒤에도 raw를 다시 읽어 해당 표식 뒤 원본 바이트의 SHA-256을 검증한다. 공급자가 앞에 헤더를 추가하는 경우는 허용하되 원본 재작성은 추정 보정하지 않고 보류한다.

IMAP의 RFC822.SIZE와 받은 원문 길이도 비교하며 잘린 원문을 성공으로 확정하지 않는다. 원문은 재시도용 디스크/DB에 저장하지 않으며 한 건씩 메모리에만 유지한다. MIME은 CRLF 헤더 구분을 요구한다. 기존에 같은 예약 헤더가 있거나 LF만 쓰는 비정상 원문은 보류한다. Gmail API는 `internalDateSource=receivedTime`으로 넣어 복구 검색의 시간 기준을 정하며 Date 헤더 자체는 보존한다. Gmail 표시 정렬 시각은 브리지 삽입 시각이 될 수 있다.

전송 의도 이후 장애가 나면 먼저 전송 표식과 원문 해시가 일치하는 유일한 메시지를 찾는다. IMAP은 전체보관함·스팸함·휴지통에서 서버 수신일로 후보를 조회하고 전송 표식이 있는 후보의 원문을 검증한다. API는 `includeSpamTrash=true`로 페이지를 순회한다.

IMAP으로 최초 범위의 과거 메일을 처리할 때는 Gmail이 이미 받은 원본도 확인한다. 아직 보내지 않은 작업에는 전송 전에, 미확정 작업에는 전송 표식 조회를 마친 뒤 이 검사를 적용한다. 네이버 원문의 최상위 `Message-ID`로 전체보관함·스팸함·휴지통을 날짜 제한 없이 검색한다. 전체보관함의 유일한 후보에서 허용한 전달 경로 헤더 이후의 모든 바이트가 네이버 원문과 같아야 한다. 헤더, 본문, 첨부를 다시 인코딩하지 않는다. 스팸·휴지통, 복수 후보, 원문 불일치, 다른 네이버 UID가 이미 쓰는 Gmail ID는 보류한다. 검색에 쓸 식별자가 없는 메일에는 기존 전송 표식 절차를 적용한다.

원문이 일치하면 SQLite의 `linking` 단계에 영구 Gmail ID, 읽음 판단의 기준값과 선택한 라벨을 먼저 저장한다. 같은 Gmail ID와 원문을 다시 확인한 뒤 필요한 사용자 라벨을 붙인다. 중간에 종료되면 해당 ID와 기준값, 라벨로 이어간다. 기본 기준값은 연결 시 관측한 Gmail 읽음 상태다. 온보딩에서 기존 Gmail 읽음 반영을 켰고 네이버 원본이 안 읽음이면 기준값은 안 읽음이다. 연결을 마친 뒤 같은 Gmail ID를 다시 조회해 읽음을 확인해야 읽음 이벤트가 생긴다. 이후에는 두 설정 모두 관측한 전환을 처리한다.

재설정에서 **현재 안 읽은 메일 전부**를 확정하면 해당 범위의 미확정 UID에 한해 `retry_requested`를 기록한다. 미리보기 이후 재전송 대상 UID가 바뀌면 다시 확인한다. 모든 조회가 성공해도 일치하는 메일이 없을 때만 원본 해시와 수신 시각을 대조해 한 번 더 보낸다. 기존 작업 ID를 유지하고 원격 쓰기 직전에 권한을 소진하므로 응답 유실이나 재시작으로 재전송이 반복되지 않는다. 검색에 누락된 기존 메일은 중복될 수 있다. 복수 일치나 원문 불일치는 계속 보류한다.

전송 표식 복구 조회는 큐 등록 시각에서 하루 전부터 최대 10,000건을 확인한다. 일치해도 모든 페이지를 확인해야 유일하다고 확정한다. 후보 상한 초과, 누락된 IMAP 응답, 조회 거부·연결 끊김은 보류한다. 대응 관계를 정한 뒤에는 저장한 Gmail 메시지 ID의 상태를 조회한다. 같은 대화에 있는 다른 메시지의 읽음은 독립적으로 처리한다. 기본 설정에서는 Trash 상태의 읽음 기준만 갱신한다.

Gmail 휴지통 정책은 SQLite에 저장하며 기존 설치의 기본은 그대로 두기다. 설정 확정 때 이미 휴지통에 있는 연동 ID는 이후 진입으로 취급하지 않는다. 실제 휴지통 진입을 관측하면 선택한 조건에 따라 네이버 읽음 또는 휴지통 이동 이벤트를 등록한다. 다시 복원했다가 버린 경우는 새 진입이다. 예전 메일은 별도 미리보기에서 선택한 폴더와 양쪽 원문을 대조한다. 승인된 네이버 폴더·UIDVALIDITY·UID·수신 시각·해시와 Gmail ID만 큐에 저장한다. 쓰기 전에 실제 Gmail 휴지통·읽음 조건과 원본을 다시 확인한다. 이동은 네이버가 특수 폴더로 알린 휴지통에 단일 UID MOVE를 보내고 목적지의 새 UID에서 원문과 수신 시각을 확인한다. 결과가 불확실한 쓰기는 자동 반복하지 않는다.

읽음 전환은 별도 이벤트로 먼저 저장한다. 원본 UIDVALIDITY/UID와 해시·서버 수신 시각을 같은 IMAP 세션에서 재검증한 뒤 Seen만 추가한다. STORE 실행 직전 의도를 기록한 이벤트는 응답/DB 기록이 유실돼도 자동 재실행하지 않는다. 성공 이후 사용자가 원본을 다시 안 읽음으로 바꾼 것을 과거 이벤트로 덮어쓰지 않기 위함이다. 이후 새로 관측한 Gmail 전환은 별도 이벤트다. 불확실 이벤트는 사람이 확인해야 한다. 정확히 한 번 처리를 보장하지 않는다.

읽음 의도는 인증/조회보다도 먼저 저장한다. 따라서 연결 전에 종료된 경우에도 해당 이벤트를 자동 재시도하지 않아 읽음 누락이 남을 수 있다. 그 대신 성공 여부가 불명확한 과거 이벤트로 사용자의 후속 안 읽음을 덮지 않는다. 이벤트 테이블에 보류 근거를 남긴다. 쓰기 중 연결을 재생성하거나 다른 UID를 찾는 경로는 없다. 이미 Deleted 플래그가 붙은 원본에도 쓰지 않는다.

## 저장, 부하, 권한

SQLite WAL + synchronous=FULL, 계정 쌍과 전송 방식의 결합 해시, DB와 별도 identity, OS 파일 잠금을 사용한다. 전송 의도와 그때 선택한 라벨을 함께 기록한다. 스키마 1은 예전 라벨을 포함한 해시를 검증한 뒤, 전송 중인 작업의 라벨과 새 계정 결합 정보를 한 트랜잭션으로 스키마 2에 저장한다. 파일 0600/디렉터리 0700이며 원문·제목·첨부·비밀번호는 DB에 없다. DB/identity 손실·불일치·지원하지 않는 스키마는 중지한다. 물리적으로 유효한 오래된 백업까지 자동 검출하지는 못하므로 복원 절차에 별도 제한이 있다.

Gmail API는 메시지를 추가할 때 요청한 라벨 ID를 함께 전달한다. Gmail IMAP은 메시지 APPEND 후 원문을 검증한다. 라벨을 사용할 때만 필요에 따라 CREATE로 라벨을 만들고 검증된 복사본에 지정한다. 네이버에 쓰는 동작은 검증된 UID에 +Seen을 추가하는 것뿐이다. 네이버 SELECT는 쓰기 직전, 읽기 점검은 EXAMINE을 쓴다. CLOSE/EXPUNGE/MOVE/COPY/DELETE는 호출하지 않는다. HTTP redirect와 자동 재전송도 끈다. 로그는 고정 오류 코드와 건수이며 공급자 오류 문자열을 출력하지 않는다.

주기당 메일함별 500 UID 구간을 발견하고 최대 25건 복사한다. 불확실 복구 및 관리 ID 읽음 폴링은 별도라 전체 API 호출 수가 25회로 제한되지는 않는다. 관리 메시지가 늘면 매 주기 조회 비용이 선형으로 늘어난다. IDLE/history 최적화는 초기 범위 밖이며 폴링 주기·처리 지연을 관측해 결정한다. Gmail history가 만료될 경우의 전체 재스캔 경로는 이번 MVP에 없다.

Neverest의 범용 원장/동기화 설계와 참고 mirror 시험의 재시작·플래그 반복·잘린 본문 사례를 검토했다. 이 프로젝트에서는 별표/삭제/양방향 상태 병합, 크기 초과 stub 생성, UIDVALIDITY 이후 유사도 재연결을 채택하지 않았다. 원본 코드나 테스트 본문을 복사하지 않았다.

## 의존성 결정

공개 crates.io 메타데이터·배포된 소스/API를 확인했으며 Cargo.lock을 포함한다. 주요 직접 의존성은 다음과 같다. 최신 버전이라는 표현을 모든 의존성에 적용하지 않는다.

| 라이브러리 | 잠금 버전 | 용도 / 라이선스 / 확인 |
|---|---|---|
| async-imap | 0.12.0 | IMAP 파싱/명령, MIT 또는 Apache-2.0; 2026-09-30 안정 릴리스, 이전 imap 2.4.1 대신 선택 |
| chrono | 0.4.45 | 최초 가져오기의 달력 날짜 검증. async-imap과 같은 잠금 버전. MIT 또는 Apache-2.0 |
| reqwest | 0.13.5 | HTTP·OAuth, MIT 또는 Apache-2.0; 2026-09-08 릴리스 |
| rusqlite | 0.42.0 | SQLite bundled/backup, MIT; 2026-11-11 릴리스, 현재 빌드/장애 시험 수행 |
| tokio | 1.54.1 | 타이머·종료·I/O, MIT; 2026-10-21 릴리스 |
| native-tls / tokio-native-tls | 0.2.18 / 0.3.1 | 검증된 IMAP TLS, MIT/Apache-2.0 및 MIT; 어댑터 0.3.1은 2023 릴리스이며 현재 Tokio와 빌드 확인 |
| sha2 / uuid | 0.11.1 / 1.29.2 | 원문 무결성·작업 식별, MIT 또는 Apache-2.0 |
| clap / serde / serde_json | 4.6.7 / 1.0.229 / 1.0.154 | CLI·설정/응답, MIT 또는 Apache-2.0 |
| console | 0.16.6 | 첫 실행 메뉴의 방향키 입력과 터미널 크기·한글 표시 너비 처리. MIT |
| toml / base64 / futures-util | 0.9.12 / 0.22.1 / 0.3.34 | 설정·API 인코딩·IMAP 스트림, MIT 또는 Apache-2.0; 해당 안정 API 계열을 잠금 |
| tempfile (시험 전용) | 3.27.0 | 재생성 가능한 합성 DB 격리, MIT 또는 Apache-2.0 |

전체 잠금 의존성의 라이선스/저장소는 [목록](dependency-licenses.tsv), 원문 고지는 [THIRD_PARTY_NOTICES](../THIRD_PARTY_NOTICES.txt)에 보존한다. target/dev 의존성도 목록에 포함되므로 Linux 배포에 모두 링크된다는 뜻은 아니다. Debian/OpenSSL 패키지 고지는 이미지의 `/usr/share/doc`에 유지한다. 정적 검사 통과를 취약점 전수 검사나 장기 유지보수 보증으로 해석하지 않는다.

## 공식 근거 (2026-11-12 확인)

- [네이버 IMAP 안내](https://help.naver.com/service/30029/contents/21344?lang=ko&osType=COMMONOS)
- [Gmail insert](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.messages/insert), [list](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.messages/list), [labels.create](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.labels/create), [scopes](https://developers.google.com/workspace/gmail/api/auth/scopes)
- [동기화](https://developers.google.com/workspace/gmail/api/guides/sync), [history 만료](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.history/list), [IMAP OAuth 권한](https://developers.google.com/workspace/gmail/imap/xoauth2-protocol), [Desktop OAuth/PKCE](https://developers.google.com/identity/protocols/oauth2/native-app)
- [async-imap](https://docs.rs/async-imap/0.12.0/async_imap/), [Neverest](https://github.com/pimalaya/neverest), [참고 읽음 시험](https://github.com/evanshawtech/chatgpt-mail-bridge/blob/2bf30d56e15de78ab47f7ba6b2f95729d419c7fb/tests/test_mirror.py). 참고 프로젝트의 정책·코드는 복제하지 않는다.
