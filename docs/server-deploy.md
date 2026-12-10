# 서버 배포

키 파일을 쓰는 서버는 [기기 서명](device-viewer-policy.md)으로 호스트와 뷰어의 신원을 확인한다. 기기 전용 키는
연결 코드를 처음 등록한 기기의 공개키에 묶이므로 따로 등록할 것이 없다. 공용 키를 쓰는 서버만 기기 공개키
등록부를 준비한다. 서버는 15초마다 등록부를 다시 읽는다.

## 목적

시그널링 서버(`lampodesk-signal`)를 인터넷에 상시로 두고, 정해진 사람들의 앱만 쓰게 하는 방법을 적는다. 서버를
처음 설치하는 순서, 키를 발급하고 폐기하는 운영, 앱에 등록하는 방법을 다룬다.

중계 서버(`lampodesk-relay`)는 "중계 서버" 절에 있다. 직접 연결이 안 되는 망에서도 접속되게 하려면 둔다.
없어도 대부분의 망에서는 접속된다.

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

## 대화형 설치

Ubuntu·Debian 계열의 systemd 서버에서 Python 3와 sudo를 사용할 수 있는 일반 계정으로 실행한다.
소스가 없는 서버에서는 저장소에 접근할 수 있는 계정으로 먼저 내려받는다.

```bash
git clone --branch relay-server --single-branch https://github.com/Ryong9/lampodesk.git
cd lampodesk
bash scripts/install-server.sh
```

1. 시그널링과 중계를 함께 설치하거나 둘 중 하나를 고른다. 시그널링을 선택하면 도메인을, 중계를 선택하면 공인 IPv4 주소를 입력한다.
2. HTTPS를 이 서버에서 처리하면 Caddy를 선택한다. 기존 프록시에서 처리하면 해당 도메인의 WebSocket 요청을 시그널링 서버로 전달한다. 두 서비스를 함께 설치하면 앞으로 발급할 기기별 연결 코드에 중계 계정을 담을 수 있다.
3. 요약을 확인하고 `y`를 입력한다. 스크립트가 빌드 도구를 설치하고, 선택한 서버를 빌드해 systemd 서비스로 시작한다. 재실행하면 기존 키와 중계 설정을 사용하고 선택한 서비스의 실행 파일을 갱신한 뒤 재시작한다.
4. 도메인의 DNS A 레코드를 집 공인 IPv4로 지정한다. Caddy를 쓸 때 공유기에서 TCP 80·443을 서버의 내부 IP로 전달하고 Linux 방화벽에서도 허용한다. 중계는 기본 UDP 3478과 UDP 49152–65535를 같은 번호로 전달한다. TCP 8443·8444는 서버 내부용이다. 통신사 공유 주소(CGNAT)를 쓰는 회선은 외부에서 들어올 수 있는 공인 주소가 필요하다.
5. 설치 마지막에 표시된 기기별 코드 발급 명령을 호스트와 뷰어에 각각 한 번씩 실행한다. 각 앱에 자기 코드를 등록하고 한쪽 PC를 휴대폰 테더링에 연결해 집 밖에서 접속을 확인한다. 뷰어에 `relayed`가 표시되면 그 연결이 중계를 거친 것이다.

## 수동 설치 순서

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
   curl -i --http1.1 -H "Connection: Upgrade" -H "Upgrade: websocket" -H "Sec-WebSocket-Version: 13" -H "Sec-WebSocket-Key: dGVzdGtleXRlc3RrZXkxMg==" https://signal.example.com/
   ```

   `401`과 `key-required`가 나오면 된다. `--http1.1`이 없으면 curl이 HTTP/2로 요청해 프록시가 `502`를 돌려준다
   (2026-12-07, Caddy 2.11에서 확인).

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
| 공용 키의 코드 다시 보기 | `lampodesk-signal key K code <ID>` |
| 폐기 기록 지우기 | `lampodesk-signal key K prune` |

**상황별 처리**

| 상황 | 할 일 |
|---|---|
| 새 사람, 새 PC | 기기 전용 키를 발급해 연결 코드를 전한다 |
| PC를 다시 설치함 | 그 PC의 옛 키를 폐기하고 새 키를 발급한다. 키는 처음 등록한 설치에 묶여 있어 같은 코드로는 다시 등록되지 않는다 |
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
| 이 기기는 서버가 허용하지 않음 | 기기 키가 등록 때와 다름(기기 키 파일을 잃었거나 설정만 복사함). 공용 키라면 등록부에 없는 기기 | 새 코드를 받아 등록. 공용 키라면 관리자에게 공개키 전달 |

## 중계 서버

두 PC가 직접 연결되지 못하는 망에서 영상과 입력을 가운데서 전달한다. 시그널링 서버와 같은 서버에 두어도 되고
따로 두어도 된다.

**준비물**

- 고정 공인 주소(IPv4)
- 방화벽에서 UDP 3478과 UDP 49152~65535 열기
- 회선과 전송량. 중계되는 접속의 영상이 전부 이 서버를 지난다

**설치 순서**

1. 실행 파일을 만든다.

   ```
   cargo build --release -p lampodesk-relay
   ```

2. 설정을 만든다. 계정 하나가 같이 만들어지고, 시그널링 서버에 줄 한 줄이 화면에 나온다.

   ```
   sudo -u lampodesk lampodesk-relay --config /var/lib/lampodesk/relay.toml init --public-ip <서버의 공인 주소>
   ```

3. 서비스로 등록한다. 시그널링 서버의 서비스 파일과 같고 `ExecStart`만 다르다.

   ```
   ExecStart=/usr/local/bin/lampodesk-relay --config /var/lib/lampodesk/relay.toml
   ```

4. 2번에서 나온 한 줄을 시그널링 서버에 준다. 줄에 계정이 들어 있으므로 명령의 인자로 쓰지 않고 입력한다.

   ```
   sudo -u lampodesk lampodesk-signal relay --file /var/lib/lampodesk/keys.json set
   ```

5. 그 뒤로 발급하는 연결 코드에 중계 서버가 담긴다. 이미 코드를 등록한 앱은 새 코드를 받아 다시 등록해야 중계
   서버를 안다. 공용 키는 `key code`로 코드를 다시 꺼내 전하면 되고, 기기 전용 키는 새 키를 발급한다.

**설정 파일의 한도**

| 항목 | 기본값 | 뜻 |
|---|---|---|
| `max_allocations` | 200 | 동시에 여는 통로 수. 중계 접속 하나가 2개를 쓴다 |
| `max_allocations_per_ip` | 100 | 한 주소가 동시에 여는 통로 수. 공유기 하나 뒤의 사람은 모두 한 주소다. 한 사무실만 쓰는 서버라면 `max_allocations`와 같게 올린다 |
| `max_kbps_per_allocation` | 40000 | 통로 하나가 한 방향으로 전달하는 속도 |
| `max_total_kbps` | 0 | 모든 통로를 합친 속도. 0은 한도 없음. 회선이 좁으면 회선보다 조금 낮게 둔다 |
| `request_rate` | 50, 500 | 답하는 요청 수: 초당, 순간 |
| `request_rate_per_ip` | 10, 60 | 같은 값, 한 주소에서 |
| `allow_private_peers` | 꺼짐 | 사설 주소로의 전달. 인터넷에 둔 서버에서는 켜지 않는다 |
| `denied_peers` | 빈 목록 | 전달하지 않을 주소나 범위(`"203.0.113.0/24"`). 서버에 공인 주소가 더 있으면 그 주소를 적는다 |

`lampodesk-relay --config <파일> check`는 설정을 읽어 쓸 수 있는지만 알려 준다.

**로그에서 볼 것**

1분마다, 값이 바뀌었을 때 한 줄이 남는다. 열린 통로 수, 거절한 통로 수(전체 한도, 주소당 한도), 전달한 양,
주소 때문에 전달하지 않은 수, 속도 한도로 버린 수, 답하지 않은 요청 수와 그 밖에 버린 데이터그램 수, 없는
계정을 댄 횟수, 소켓 오류 횟수가 들어 있다. 통로가 닫힐 때는 계정, 요청한 주소, 전달한 양이 남는다.

| 숫자 | 뜻 |
|---|---|
| 주소당 한도로 거절한 통로 | 한 사무실의 사용이 한도에 닿았거나, 한 사람이 통로를 많이 여는 중. 앞의 경우면 `max_allocations_per_ip`를 올린다 |
| 답하지 않은 요청이 계속 늘어남 | 누군가 요청을 쏟아붓는 중. 열린 접속은 유지되지만 새 접속이 늦어질 수 있다 |
| 속도 한도로 버린 수가 정상 사용 중에 늘어남 | `max_kbps_per_allocation`이나 `max_total_kbps`가 영상 설정보다 낮다 |
| 없는 계정 | 옛 코드를 등록한 앱이 있거나, 계정을 추측하는 중 |

서버가 스스로 멈추면 0이 아닌 코드로 끝난다. 서비스 설정의 `Restart=always`가 다시 띄운다.

**한계**

- 계정 하나를 모든 앱이 같이 쓴다. 한 기기만 막을 수 없다. 계정이 새면 설정의 계정을 바꾸고 `relay set`을 다시
  한 뒤 모두에게 새 코드를 전해야 한다. 바꾸는 동안에는 설정의 `users`에 옛 계정과 새 계정을 같이 둔다.
- 앱은 중계 서버에 UDP로만 접속한다. UDP를 막는 망에서는 중계 서버가 있어도 접속되지 않는다.
- IPv4만 받는다.
- 서버의 공인 주소로는 현재 사용 중인 중계 통로의 포트에만 전달한다. 서버와 같은 공유기 뒤에 있는 PC는 서버와 공인
  주소가 같으므로, 그 PC와의 접속은 양쪽이 모두 중계를 쓰는 경로로 이어진다.
- 공인 주소가 서버에 직접 붙지 않는 클라우드에서는, 호스트와 뷰어가 둘 다 중계를 쓸 때 서버가 자기 공인
  주소로 보낸 통신이 되돌아와야 한다. 클라우드마다 다르므로 올린 뒤 확인한다.

## 한계

- 기기 전용 키는 "먼저 등록한 기기가 주인"이라는 뜻이다. 설정 파일을 통째로 복사한 PC는 막지 못한다. 관리
  화면에서 키마다 마지막으로 쓰인 때를 보고, 이상하면 폐기한다.
- 프록시 뒤에서는 서버에 보이는 주소가 모두 프록시의 주소다. 그래서 키의 "마지막 주소"는 지금 뜻이 없다.
  프록시가 알려 주는 실제 주소를 읽는 것은 2차의 일이다.
- 등록된 키를 다른 기기가 보여 주면 서버 로그에 그 횟수가 남는다. 코드가 샜다는 신호이므로 그 키를 폐기한다.
- 서버의 로그에 "키 파일을 읽을 수 없다"가 나오면 그동안 폐기한 키가 계속 받아들여지고 있다는 뜻이다. 파일의
  소유자와 내용을 바로 확인한다.
- Windows에 서버를 둘 때는 중계 설정 파일(`relay.toml`), 키 파일, 잠금 파일, 출입증 파일이 폴더의 권한을 따른다. 서버 계정만 읽을 수 있는
  폴더에 둔다.
- 공개 주소는 `wss://`여야 한다. `ws://` 주소로는 `init`이 키 파일을 만들지 않고, 앱도 그런 코드를 받지 않는다.
- 키는 서버를 쓸 자격일 뿐이다. 각 PC에 접속하려면 그 PC의 ID와 비밀번호가 따로 있어야 한다.
- 키를 가진 사람이 서버에 요청을 쏟아붓는 것은 아직 막지 않는다(`docs/signal-hardening.md`의 "2차 이후의 설계").
- 서버를 다시 띄울 때 진행 중이던 접속이 어떻게 되는지는 확인하지 않았다. 사람이 적은 시간에 한다.

## 확인 상태

2026-12-01에는 맥에서 실제 서버 CLI와 임시 설정을 사용해 대화형 설치의 세 가지 서비스 선택, 취소, 재설치 시 키와 중계 계정 보존을 확인했다. 패키지 관리자, systemd, Caddy는 시험용 명령으로 대체했다. Linux 실기 설치, 인증서 발급, 공유기를 거치는 외부 접속은 확인할 항목이다.

2026-11-28 기준이다. 시그널링 서버와 키, 중계 서버의 동작은 맥 한 대 안에서 확인했다. 이 문서의 리눅스 설치 순서, systemd 등록,
Caddy 구성은 실제 서버에서 해 본 것이 아니다. 서버가 준비되면 이 순서대로 해 보고 고친다.

## 관련 문서

- `docs/signal-hardening.md`의 "1차 개발"
- `docs/relay-server-design.md` (`relay-server` 브랜치)
