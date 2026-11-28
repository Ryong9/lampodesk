# 서버 배포

## 목적

시그널링 서버(`lampodesk-signal`)를 인터넷에 상시로 두고, 정해진 사람들의 앱만 쓰게 하는 방법을 적는다. 서버를
처음 설치하는 순서, 키를 발급하고 폐기하는 운영, 앱에 등록하는 방법을 다룬다.

중계 서버는 아직 없다. 만들어지면 이 문서에 더한다.

## 구성

| 요소 | 역할 | 듣는 곳 |
|---|---|---|
| TLS 프록시 (Caddy 등) | 인증서를 받고 갱신하며, 암호화된 접속을 받아 서버로 넘김 | 인터넷, TCP 443 |
| `lampodesk-signal` | 시그널링 서버 | 서버 PC 안, `127.0.0.1:8443` |
| 관리 화면 | 키 발급과 폐기 | 서버 PC 안, `127.0.0.1:8444` |

서버는 암호화하지 않은 WebSocket으로 말한다. 그래서 인터넷에 직접 열지 않고 프록시 뒤에 둔다. 서버의 기본 수신
주소가 서버 PC 안으로 되어 있는 것도 그 때문이다.

## 준비물

- 리눅스 서버 한 대. 1코어, 1GB면 충분하다
- 서버를 가리키는 도메인 (예: `signal.example.com`)
- 방화벽에서 TCP 443 열기. 8443과 8444는 열지 않는다

## 설치 순서

1. 서버에서 실행 파일을 만든다.

   ```
   cargo build --release -p lampodesk-signal
   ```

   결과는 `target/release/lampodesk-signal`이다. 서버의 실행 경로(예: `/usr/local/bin`)로 옮긴다.

2. 서버 전용 계정과 폴더를 만든다. 키 파일은 이 계정만 읽을 수 있어야 한다.

   ```
   sudo useradd --system --home /var/lib/lampodesk --create-home lampodesk
   ```

3. 키 방식을 골라 키 파일을 만든다. `--public-url`은 앱이 접속하게 될 주소이고, 모든 연결 코드에 들어간다.

   기기마다 키를 따로 줄 때:

   ```
   sudo -u lampodesk lampodesk-signal init --file /var/lib/lampodesk/keys.json --public-url wss://signal.example.com --mode per-device
   ```

   키 하나를 모두가 같이 쓸 때:

   ```
   sudo -u lampodesk lampodesk-signal init --file /var/lib/lampodesk/keys.json --public-url wss://signal.example.com --mode shared
   ```

   공용 키를 고르면 연결 코드가 바로 화면에 나온다.

4. 서버를 서비스로 등록한다. 죽으면 다시 뜨게 한다. `/etc/systemd/system/lampodesk-signal.service`:

   ```
   [Unit]
   Description=lampodesk signaling server
   After=network-online.target
   Wants=network-online.target

   [Service]
   User=lampodesk
   ExecStart=/usr/local/bin/lampodesk-signal --keys /var/lib/lampodesk/keys.json --state /var/lib/lampodesk/state.json
   Restart=always
   RestartSec=2
   NoNewPrivileges=true
   ProtectSystem=strict
   ReadWritePaths=/var/lib/lampodesk

   [Install]
   WantedBy=multi-user.target
   ```

   ```
   sudo systemctl enable --now lampodesk-signal
   ```

5. 프록시를 둔다. Caddy의 `/etc/caddy/Caddyfile`:

   ```
   signal.example.com {
       reverse_proxy 127.0.0.1:8443
   }
   ```

   Caddy는 인증서를 스스로 받고 갱신한다. 앱이 보내는 머리말(`Authorization`, `X-Lampodesk-Device`)은 그대로
   넘어간다.

6. 확인한다. 키 없이 접속하면 거절되어야 한다.

   ```
   curl -i -H "Connection: Upgrade" -H "Upgrade: websocket" -H "Sec-WebSocket-Version: 13" -H "Sec-WebSocket-Key: dGVzdGtleXRlc3RrZXkxMg==" https://signal.example.com/
   ```

   `401`과 `key-required`가 나오면 된다.

## 파일

| 파일 | 내용 | 주의 |
|---|---|---|
| `keys.json` | 발급한 키. 기기별 키는 해시만, 공용 키는 원문 | 서버 계정만 읽게 둔다. 백업에 들어가면 공용 키도 같이 들어간다 |
| `keys.json.lock` | 키 파일을 고칠 때 잡는 잠금 | 지우지 않는다 |
| `keys.json.admin-token` | 관리 화면의 출입증. 서버가 뜰 때마다 새로 만든다 | 서버 계정만 읽게 둔다 |
| `state.json` | 어느 ID가 어느 호스트의 것인지 | 잃으면 ID를 먼저 등록하는 쪽이 주인이 된다. 백업한다 |

## 키 운영

**관리 화면**

화면은 서버 PC 안에서만 열린다. 자기 PC에서 열려면 SSH로 포트를 넘겨받는다.

1. 자기 PC에서: `ssh -L 8444:127.0.0.1:8444 <서버>`. 양쪽 포트 번호를 같게 하고 주소는 `127.0.0.1`로 쓴다.
   화면은 자기 주소가 아닌 이름으로 온 요청(`localhost`, 다른 포트)을 받지 않는다
2. 서버에서: `sudo -u lampodesk lampodesk-signal admin-url --keys /var/lib/lampodesk/keys.json`
3. 나온 주소를 자기 PC의 브라우저에 붙여 넣는다

주소의 `#` 뒤가 출입증이다. 이 주소를 가진 사람은 키를 발급하고 폐기할 수 있으므로 남에게 보이지 않게 한다.
서버를 다시 띄우면 주소가 바뀐다.

**명령줄**

화면과 같은 일을 한다. 서버가 돌고 있어도 쓸 수 있다. 아래에서 `K`는 `--file /var/lib/lampodesk/keys.json`이다.

반드시 서버 계정으로 실행한다(`sudo -u lampodesk ...`). root로 실행하면 키 파일이 root의 것이 되어 서버가 읽지
못하게 되므로, 명령이 거절한다.

| 하려는 일 | 명령 |
|---|---|
| 기기 전용 키 발급 | `lampodesk-signal key K add "홍길동 노트북"` |
| 공용 키 발급 | `lampodesk-signal key K add "모두" --shared` |
| 목록 | `lampodesk-signal key K list` |
| 폐기 | `lampodesk-signal key K revoke <ID>` |
| 기기 묶음 풀기 | `lampodesk-signal key K unbind <ID>` |
| 공용 키의 코드 다시 보기 | `lampodesk-signal key K code <ID>` |
| 폐기 기록 지우기 | `lampodesk-signal key K prune` |

**상황별 처리**

| 상황 | 할 일 |
|---|---|
| 새 사람, 새 PC | 기기 전용 키를 발급해 연결 코드를 전한다 |
| PC를 다시 설치함 | 그 키의 묶음을 풀어 주면 같은 코드로 다시 등록된다. 코드를 잃었으면 폐기하고 새로 발급한다 |
| 퇴사, PC 분실 | 그 키를 폐기한다. 접속해 있던 연결은 바로 끊긴다 |
| 연결 코드가 엉뚱한 사람에게 보임 | 아직 등록 전이면 폐기하고 새로 발급한다. 이미 등록됐으면 그 사람은 쓸 수 없다 |
| 공용 키가 샘 | 새 공용 키를 발급해 모두에게 전하고, 모두 바꾼 뒤 옛 키를 폐기한다 |
| 공용에서 기기별로 바꾸기 | 기기 전용 키를 모두에게 나눠 준 뒤 공용 키를 폐기한다 |

연결 코드를 전할 때는 남이 보는 곳(단체 대화방, 메일 전체 회신)에 올리지 않는다. 기기 전용 키의 코드는 처음
등록한 기기의 것이 되므로, 받은 사람이 바로 등록하게 한다.

## 앱에 등록

- 앱의 설정에서 "연결 코드"에 붙여 넣고 "코드 등록"을 누른다.
- 명령줄로는 `lampodesk-agent ctl enroll`을 실행하고 코드를 입력한다. 입력한 글자는 화면에 보이지 않는다.
- 등록하면 서버 주소가 코드에 든 주소로 바뀐다. 따로 설정할 것은 없다.
- 한 PC의 호스트와 뷰어는 같은 설정을 쓰므로 한 번만 등록한다.

앱이 서버에 거절당하면 사유가 나온다.

| 사유 | 뜻 | 할 일 |
|---|---|---|
| 연결 코드가 필요함 | 등록하지 않은 앱 | 관리자에게 코드를 받아 등록 |
| 키를 받아 주지 않음 | 폐기됐거나 다른 서버의 코드 | 새 코드를 받아 등록 |
| 다른 기기의 키 | 다른 PC에서 이미 등록한 코드 | 이 PC의 코드를 따로 받아 등록 |

## 한계

- 기기 전용 키는 "먼저 등록한 기기가 주인"이라는 뜻이다. 설정 파일을 통째로 복사한 PC는 막지 못한다. 관리
  화면에서 키마다 마지막으로 쓰인 때를 보고, 이상하면 폐기한다.
- 프록시 뒤에서는 서버에 보이는 주소가 모두 프록시의 주소다. 그래서 키의 "마지막 주소"는 지금 뜻이 없다.
  프록시가 알려 주는 실제 주소를 읽는 것은 2차의 일이다.
- 등록된 키를 다른 기기가 보여 주면 서버 로그에 그 횟수가 남는다. 코드가 샜다는 신호이므로 그 키를 폐기한다.
  이때 묶음을 풀면 안 된다. 풀리는 순간 먼저 등록하는 쪽이 주인이 된다.
- 서버의 로그에 "키 파일을 읽을 수 없다"가 나오면 그동안 폐기한 키가 계속 받아들여지고 있다는 뜻이다. 파일의
  소유자와 내용을 바로 확인한다.
- Windows에 서버를 둘 때는 키 파일, 잠금 파일, 출입증 파일이 폴더의 권한을 따른다. 서버 계정만 읽을 수 있는
  폴더에 둔다.
- 공개 주소는 `wss://`여야 한다. `ws://` 주소로는 `init`이 키 파일을 만들지 않고, 앱도 그런 코드를 받지 않는다.
- 키는 서버를 쓸 자격일 뿐이다. 각 PC에 접속하려면 그 PC의 ID와 비밀번호가 따로 있어야 한다.
- 키를 가진 사람이 서버에 요청을 쏟아붓는 것은 아직 막지 않는다(`docs/signal-hardening.md`의 "2차 이후의 설계").
- 서버를 다시 띄울 때 진행 중이던 접속이 어떻게 되는지는 확인하지 않았다. 사람이 적은 시간에 한다.

## 확인 상태

2026-11-28 기준이다. 서버와 키의 동작은 맥 한 대 안에서 확인했다. 이 문서의 리눅스 설치 순서, systemd 등록,
Caddy 구성은 실제 서버에서 해 본 것이 아니다. 서버가 준비되면 이 순서대로 해 보고 고친다.

## 관련 문서

- `docs/signal-hardening.md`의 "1차 개발"
- `docs/relay-server-design.md` (`relay-server` 브랜치)
