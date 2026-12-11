# lampodesk

NAT 뒤의 PC를 원격으로 보고 조작하는 원격 데스크톱. Rust, WebRTC(P2P) 기반.

| 크레이트 | 실행 파일 | 역할 |
|---|---|---|
| `crates/host` | `lampodesk-host` | 화면 캡처 → 하드웨어 인코딩 → 송출, 입력 주입 |
| `crates/viewer` | `lampodesk-viewer` | 수신 → 디코딩 → 표시, 입력·클립보드·파일 송신 |
| `crates/signal` | `lampodesk-signal` | 호스트와 뷰어를 소개해 주는 시그널링 서버 |
| `crates/relay` | `lampodesk-relay` | 직접 연결이 안 되는 두 PC 사이에서 영상과 입력을 전달하는 중계 서버 |
| `crates/agent` | `lampodesk-agent` | 백그라운드에서 설정과 호스트를 관리하는 에이전트 |
| `crates/app` | `lampodesk` | 에이전트를 조작하고 다른 PC로 접속하는 컨트롤러 창 |
| `crates/control` | – | 에이전트와 컨트롤러 사이의 로컬 제어 통로 |
| `crates/core`, `crates/proto` | – | 공용 코드와 통신 규격 |
| `crates/trust` | – | 기기 코드 계산과 호스트·뷰어의 로컬 신뢰 목록 |
| `crates/enroll` | – | 서버의 접근 키를 앱에 전하는 연결 코드와 그 전송 규약 |
| `crates/vt` | – | macOS VideoToolbox 디코더와 인코더 |

## 빌드

```
cargo build --release
cargo test --workspace
```

- Windows: Visual Studio C++ 빌드 도구 필요.
- macOS: `xcode-select --install` 후 같은 명령. 뷰어가 대상이다. 호스트는 구현 중이며 화면 보기, 조작, 포인터 모양
  전달까지 들어 있다(`docs/macos-host-design.md`).

## 버전

릴리즈는 버전 태그(`v1.0.1`)가 달린 커밋이다. 컨트롤러, 에이전트, 호스트, 뷰어, 서버가 모두 같은 버전을 쓰고,
프로그램이 보여 주는 버전은 빌드할 때 그 태그에서 읽는다.

| 빌드한 커밋 | 보이는 버전 |
|---|---|
| 태그가 달린 커밋 | `1.0.1` |
| 태그 뒤의 커밋 | `1.0.1+20261211` (그 커밋의 날짜) |
| git 정보가 없는 소스 | `1.0.1` |

**릴리즈 순서**

1. `Cargo.toml`의 `[workspace.package] version`을 새 번호로 바꾸고 커밋한다.
2. 그 커밋을 `main`에 넣고 `git tag v<번호>`로 태그를 단 뒤 `git push origin v<번호>`로 올린다.

`Cargo.toml`의 번호와 태그의 번호는 같아야 한다. 다르면 빌드가 경고를 낸다. 번호만 바꾸고 태그를 아직 달지 않은
커밋은 `1.0.2+20261220`처럼 보여 릴리즈와 구분된다. `git archive`로 묶은 소스에서도 같은 버전이 나온다.

**버전 확인 위치**

| 위치 | 내용 |
|---|---|
| 모든 프로그램의 `--version` | 버전 |
| 컨트롤러 좌측 맨 아래 | 버전. 연결된 에이전트의 버전이 다르면 그 버전도 표시 |
| Windows 파일 속성의 "자세히" | 파일 버전, 제품 버전 |
| macOS Spotlight | `mdls -name kMDItemVersion <실행 파일>`. 프로그램을 한 번 실행한 뒤부터 표시 |
| macOS 실행 파일 안의 정보 | `otool -P <실행 파일>` |

macOS 앱 번들의 `Info.plist`에는 `crates/buildinfo`의 릴리스 번호(`CFBundleShortVersionString`)와
전체 버전(`CFBundleVersion`)이 들어간다. [macOS 앱과 DMG 빌드](packaging/macos/README.md)에서
서명 키체인 설정과 설치 방법을 확인할 수 있다.

## 실행

컨트롤러의 **설정 → 화면 모드**에서 시스템(기본값), 라이트, 다크를 선택할 수 있다.
선택한 모드는 컨트롤러와 안내창에 바로 적용되고 사용자별로 저장된다. 에이전트가 꺼져 있어도 변경할 수 있다.

```
lampodesk-signal --local-test                    # 루프백 개발 시험 전용
lampodesk-host info                              # 이 PC의 ID와 비밀번호
lampodesk-host set-password                      # 비밀번호 교체 (값을 주면 그 값, 8자 이상)
lampodesk-host                                   # 이 PC 공유 시작 (ID만 출력)
lampodesk-viewer connect 123-456-789             # 다른 PC에서 접속 (비밀번호 입력)
```

인터넷에 둘 시그널링 서버는 TLS 프록시 뒤에 두고 `--keys`로 실행한다. 앱에는 기기마다 발급한 연결 코드를
등록한다. 코드를 처음 등록한 기기의 서명 키가 그 코드에 묶여, 그 뒤로 그 코드는 그 기기만 쓸 수 있다.
검증된 뷰어의 요청은 호스트로 전달되며, 호스트 에이전트가 비밀번호 확인과 접속 수락 설정에 따라 접속을
결정한다.
[기기 인증과 호스트 접속 수락](docs/device-viewer-policy.md) · [서버 설치](docs/server-deploy.md)

비밀번호는 `info`와 `set-password`에서만 출력된다. 뷰어는 화면에 표시되지 않는 입력란으로 받으며,
스크립트에서는 `LAMPODESK_PASSWORD` 환경 변수로 넘긴다. 명령줄 옵션은 없다.

설정 파일은 Windows `%APPDATA%\lampodesk\config.toml`, macOS `~/Library/Application Support/lampodesk/config.toml`.
양쪽 모두 `signal_url`을 시그널링 서버 주소로 맞춘다. 직접 연결이 안 되는 망을 위한 TURN 서버는
`[[ice_servers]]`에 추가한다.

```toml
signal_url = "wss://signal.example.com"

[[ice_servers]]
urls = ["stun:stun.l.google.com:19302"]

[[ice_servers]]
urls = ["turn:turn.example.com:3478"]
username = "user"
credential = "secret"
```

뷰어 창에 파일을 끌어다 놓으면 호스트의 다운로드 폴더로 전송된다. 텍스트 클립보드는 양방향으로 동기화된다.
뷰어 창 위쪽의 도구 막대에서 파일 보내기, 보기 전용, 전체 화면, 접속 끊기를 할 수 있다. 전체 화면은
Windows에서 `Ctrl+Alt+Enter`, macOS에서 `Ctrl+Cmd+F`로도 바꾼다. 전체 화면에서는 화면 오른쪽 가장자리의
손잡이를 누르면 도구 막대가 열리고, 손잡이를 누른 채 끌면 위아래로 옮겨진다.
뷰어는 호스트가 보내는 파일을 기본으로 거부한다. 받으려면 뷰어 쪽 설정에 아래를 넣는다.

```toml
[viewer]
accept_files = true
```

## 신뢰하는 기기

호스트와 뷰어를 모두 원격 프로토콜 v2로 업데이트한다. 신뢰한 기기도 접속할 때마다 비밀번호가 필요하다.

- 호스트의 **설정 → 신뢰하는 기기**에서 모르는 기기의 접속을 직접 허용하도록 바꿀 수 있다. 요청에 30초 동안 응답하지 않으면 거절된다. 한 번 허용한 기기는 자동으로 신뢰하지 않는다.
- 뷰어의 **다른 PC로 접속**에서 **이 PC를 신뢰**를 선택하거나 `lampodesk-viewer connect <ID> --trust-pc`로 접속한다. 저장한 ID에 다른 키가 나타나면 화면을 열기 전에 이전 코드와 현재 코드를 보여 준다.
- 양쪽 코드를 대조하려면 호스트는 설정 카드를 열고 뷰어는 `lampodesk-viewer device-code`를 실행한다. Windows에서 신뢰 목록을 변경하려면 관리자 확인이 필요하다.

[신뢰하는 기기 설계 및 검증 범위](docs/trusted-devices-design.md)

## Linux 서버 설치

Ubuntu·Debian에서 `relay-server` 브랜치의 저장소를 열고 일반 사용자로 실행한다.

```bash
bash scripts/install-server.sh
```

집 서버 한 대에 두 서비스를 함께 두려면 첫 메뉴에서 Enter를 누른다. 설치기는 도메인, HTTPS 설정, 중계용 공인 IPv4 주소를 묻고 적용 전에 선택한 내용을 보여준다. [서버 배포와 포트포워딩](docs/server-deploy.md#대화형-설치)

## PC에서 시그널링 서버 운영

전용 서버를 두기 어려울 때, 늘 켜 두는 PC 한 대에서 시그널링 서버를 돌리는 방법이다. 호스트나 뷰어로 쓰는 PC여도
된다. 키 운영과 중계 서버는 [서버 배포](docs/server-deploy.md)를 따른다.

**조건**

| 항목 | 내용 |
|---|---|
| 전원 | 서버 PC가 켜져 있고 잠들지 않아야 함. 꺼져 있는 동안에는 새 접속 불가. 이미 연결된 접속은 유지 |
| 회선 | 밖에서 들어올 수 있는 공인 IPv4. 통신사 공유 주소(CGNAT) 회선은 불가 |
| 공유기 | 포트 전달 설정 권한 |
| 도메인 | 서버 PC의 공인 주소를 가리키는 이름. 인증서 발급에 필요 |

**구성**

| 요소 | 역할 | 듣는 곳 |
|---|---|---|
| Caddy | 인증서 발급과 갱신, 암호화된 접속을 받아 서버로 전달 | 인터넷, TCP 80·443 |
| `lampodesk-signal` | 시그널링 서버 | 이 PC 안, `127.0.0.1:8443` |
| 관리 화면 | 키 발급과 폐기 | 이 PC 안, `127.0.0.1:8444` |

**순서**

아래에서 `signal.example.com`은 준비한 도메인, `<폴더>`는 키 파일을 둘 폴더다. 폴더는 macOS에서
`~/Library/Application Support/lampodesk-signal`, Windows에서 `%LOCALAPPDATA%\lampodesk-signal`처럼 자기 계정만
읽는 곳으로 한다.

1. 도메인을 준비한다. 고정 주소가 없는 가정용 회선은 DuckDNS 같은 동적 DNS에서 이름을 만들고, 집의 공인 IPv4를
   가리키게 한다. 공인 주소가 바뀌면 이름도 따라가도록 공유기의 DDNS 기능이나 그 서비스의 갱신 방법을 쓴다.

2. 공유기에서 서버 PC의 내부 IP를 고정하고(DHCP 예약), TCP 80과 443을 그 IP로 전달한다. 8443과 8444는
   전달하지 않는다.

3. 서버 실행 파일을 만든다. 결과는 `target/release/lampodesk-signal`이다.

   ```
   cargo build --release -p lampodesk-signal
   ```

4. 키 파일을 만든다. `--public-url`은 앱이 접속할 주소이고 모든 연결 코드에 들어간다. `wss://`여야 한다. 기기마다
   키를 따로 주려면 `per-device`, 키 하나를 모두가 쓰려면 `shared`다.

   ```
   lampodesk-signal init --file <폴더>/keys.json --public-url wss://signal.example.com --mode per-device
   ```

5. 서버를 띄운다. 창을 닫으면 서버도 꺼진다.

   ```
   lampodesk-signal --keys <폴더>/keys.json --state <폴더>/state.json
   ```

6. Caddy를 설치하고(macOS는 `brew install caddy`, Windows는 <https://caddyserver.com/download>) 아래 내용으로
   `Caddyfile`을 만들어 띄운다. Caddy가 인증서를 스스로 받고 갱신한다. 운영 체제의 방화벽이 물으면 허용한다.

   ```
   signal.example.com {
       reverse_proxy 127.0.0.1:8443
   }
   ```

   ```
   caddy run --config <폴더>/Caddyfile --adapter caddyfile
   ```

7. 서버 PC 자신도 앱을 쓴다면, 이 PC의 hosts 파일에 도메인을 이 PC로 돌리는 줄을 넣는다. 집 안에서 자기 공인
   주소로 나갔다 돌아오는 접속을 넘겨 주지 않는 공유기가 많다. 파일은 macOS에서 `/etc/hosts`, Windows에서
   `C:\Windows\System32\drivers\etc\hosts`이고 관리자 권한으로 고친다.

   ```
   127.0.0.1 signal.example.com
   ```

8. 연결 코드를 발급해 각 PC의 앱에 등록한다. 앱에서는 설정의 "연결 코드"에 넣는다.

   ```
   lampodesk-signal key --file <폴더>/keys.json add "홍길동 노트북"
   ```

   브라우저로 하려면 아래 명령이 알려 주는 주소를 이 PC의 브라우저에서 연다. 주소를 가진 사람은 키를 발급하고
   폐기할 수 있으므로 남에게 보이지 않게 한다.

   ```
   lampodesk-signal admin-url --keys <폴더>/keys.json
   ```

9. 확인한다. 키 없이 접속하면 `401`과 `key-required`가 나와야 한다. `502`가 나오면 서버가 떠 있지 않은 것이다.
   그다음 한쪽 PC를 휴대폰 테더링에 연결해 집 밖에서 접속해 본다.

   ```
   curl -i --http1.1 -H "Connection: Upgrade" -H "Upgrade: websocket" -H "Sec-WebSocket-Version: 13" -H "Sec-WebSocket-Key: dGVzdGtleXRlc3RrZXkxMg==" https://signal.example.com/
   ```

**운영할 때의 주의**

- 절전: 서버 PC가 잠들면 서버도 멈춘다. macOS는 시스템 설정의 배터리(또는 에너지)에서 전원에 연결된 동안 잠들지
  않게 하고, Windows는 전원 설정에서 절전을 "안 함"으로 한다.
- 다시 시작: 서버와 Caddy는 창에서 띄운 프로그램이라 재부팅하거나 로그아웃하면 꺼진다. 다시 띄워야 한다.
  `state.json`을 같은 자리에 두면 각 PC의 ID가 유지된다.
- 주소 변경: 공인 주소가 바뀌었는데 도메인이 따라가지 않으면 모든 앱이 서버를 찾지 못한다.
- 파일: `keys.json`과 `state.json`은 [서버 배포의 "파일"](docs/server-deploy.md#파일)대로 다루고 백업한다.
- 서버가 보는 것: 서버는 영상, 입력, 비밀번호를 보지 못한다. 소개와 연결 정보 중계만 한다.

**확인 상태**

macOS에서는 이 구성(Homebrew의 Caddy, DuckDNS 도메인, 공유기 포트 전달, hosts 항목)으로 맥과 Windows PC가
서로 접속하는 것을 확인했다(2026-12-07). Windows PC를 서버로 쓰는 경우는 확인하지 않았다.

## Windows 설치와 업데이트

`lampodesk-<버전>-windows-x64-setup.exe`를 실행하고 Windows 권한 상승을 승인한다.
설치 프로그램은 컨트롤러·에이전트·뷰어를 `%ProgramFiles%\lampodesk`에 넣고 Windows 서비스를 등록한다.
설치 직후에는 서비스를 한 번 시작한다. 시작 메뉴에서 **lampodesk**를 열면 첫 실행 안내에서 **나중에** 또는 **자동 시작 켜기**를 선택할 수 있다.
**설정 › 에이전트**에서 실행 상태와 버전을 확인하고 시작·중지·다시 시작하거나 다음 부팅부터 자동 시작할지 바꿀 수 있다.
첫 설치에서 **원격 접속 받기**는 꺼져 있다. 이 PC로 접속받으려면 홈에서 직접 켠다.
Windows 릴리스는 서비스로만 원격 접속을 받는다. 사용자 모드와 별도 에이전트 프로필은 디버그 빌드에서 사용한다.
새 설치 파일로 업데이트하면 접속이 끊긴 뒤 기존 ID와 설정으로 서비스가 다시 시작된다.
Windows의 **설치된 앱**에서 제거하면 기본적으로 서비스 ID와 설정을 재설치용으로 보존한다. 제거할 때 영구 삭제를 선택할 수 있다.

빌드에는 Windows x64 MSVC Rust와 한국어 언어 파일을 포함한 Inno Setup 6(6.4 이상)이 필요하다.
저장소 루트에서 PowerShell로 `.\packaging\windows\build.ps1`을 실행하면 `target\installers`에 서명되지 않은 설치 파일이 생성된다.

## 테스트

- `cargo test --workspace` — 단위 테스트.
- `bash scripts/e2e.sh release` — 한 PC에서 시그널링 서버·호스트·뷰어를 띄워 연결, 인증, 영상을 확인.
- `lampodesk-host dump --out x.h264 --seconds 5 --constant-rate` — 캡처·인코딩 지연 측정.
- `lampodesk-viewer bench x.h264` / `lampodesk-viewer play x.h264` — 디코딩 속도 측정 / 파일 재생.

## 보안 구조

- 시그널링 서버는 영상, 입력, 비밀번호를 보지 못한다. 소개와 연결 정보 중계만 한다.
- 비밀번호는 SPAKE2로 검증하고, 양쪽이 본 DTLS 지문을 함께 확인한다. 서버가 중간에 끼어들면 지문이
  달라져 인증이 실패한다.
- 인증 전에는 캡처, 인코딩, 입력 주입이 시작되지 않는다.
- 설정 파일에는 비밀번호, 시그널링 토큰, TURN 자격 증명이 평문으로 들어 있다. macOS와 Linux에서는 소유자만
  읽을 수 있게(0600) 저장하고, 권한이 더 넓은 파일은 불러올 때 좁힌다. Windows는 사용자 프로필 폴더의
  기본 권한에 맡긴다.
- 호스트는 8자보다 짧은 비밀번호가 설정 파일에 있으면 실행을 거부한다.
- 다른 PC의 시그널링 서버에 `ws://`로 붙으면 토큰이 평문으로 전송되므로 시작할 때 경고한다.
- 인증 시도는 시작 시점에 실패로 먼저 세고 성공하면 되돌린다. 응답만 보고 끊은 시도도 실패로 남는다.
- 같은 주소(IPv4는 주소 하나, IPv6는 /48)에서 5분 안에 5번 실패하면 그 주소만 잠긴다. 주소를 확인할 수
  없는 뷰어는 모두 한 묶음으로 센다.
- 모든 주소의 최근 실패가 10번을 넘으면 그 뒤의 인증 응답을 0.5초씩, 최대 8초까지 늦춘다. 주소를 많이
  가진 공격자의 시도 속도를 줄이되, 올바른 비밀번호를 가진 사용자는 잠기지 않고 기다리기만 한다.

## 자원 보호

각 프로그램은 자기 메모리 사용량을 1초마다 확인하고, 한도를 넘으면 사유를 남기고 스스로 종료한다(종료 코드
86). 프로그램의 결함이 PC 전체를 멈추게 하는 일을 막기 위한 장치다. 한도의 절반을 넘으면 경고를 한 번 남긴다.

| 프로그램 | 기본 한도 |
|---|---|
| `lampodesk-viewer`, `lampodesk-host`, `lampodesk-agent` | 3072MB |
| `lampodesk` (컨트롤러) | 1536MB |
| `lampodesk-signal` | 1024MB |

`LAMPODESK_MEMORY_LIMIT_MB` 환경 변수로 한도를 바꾼다. `0`이면 확인을 끈다. 측정값은 macOS에서는 물리 메모리
사용량(그래픽 드라이버와 공유하는 메모리, 압축된 메모리 포함), Windows에서는 전용 커밋 크기다.

## 알려진 한계

- 인증 잠금은 호스트가 보는 주소 기준이다. 같은 공인 IP를 쓰는 사람들(사무실 NAT, 통신사 NAT, 같은 TURN
  중계 서버)은 잠금을 공유하므로, 그 안의 누군가가 5번 실패하면 같은 주소의 다른 사용자도 5분간 잠긴다.
- 호스트는 Windows만 완성되어 있다. macOS 호스트는 Windows 뷰어에서 화면 보기와 마우스, 한글 입력까지
  확인했고 나머지 조작은 확인 전이다. 화면 기록 권한이 필요하고, 조작에는 손쉬운 사용 권한도 필요하다. 하드웨어 H.264 인코더가 없는 PC에서는 동작하지 않는다.
- 호스트가 일반 권한으로 실행되므로 관리자 권한 창, UAC 창, 로그인 화면은 조작할 수 없다.
  (SYSTEM 서비스로 설치해야 해결된다.)
- macOS 뷰어의 VideoToolbox 디코더에 문제가 있으면 `--software-decoder`로 소프트웨어 디코더를 쓴다.
- Windows 뷰어의 디코딩은 아직 CPU에서 한다(2560x1600에서 프레임당 약 8ms).
- 뷰어에 ID 입력 화면이 없어 명령행으로 접속한다.

## 라이선스

GNU General Public License v3.0 이상(`GPL-3.0-or-later`). 전문은 [LICENSE](LICENSE)에 있다.
