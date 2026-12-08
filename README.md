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

## 실행

```
lampodesk-signal                                 # 시그널링 서버. 기본은 이 PC 안(127.0.0.1:8443)에서만 받음
lampodesk-host info                              # 이 PC의 ID와 비밀번호
lampodesk-host set-password                      # 비밀번호 교체 (값을 주면 그 값, 8자 이상)
lampodesk-host                                   # 이 PC 공유 시작 (ID만 출력)
lampodesk-viewer connect 123-456-789             # 다른 PC에서 접속 (비밀번호 입력)
```

시그널링 서버는 아무 옵션 없이 띄우면 누구나 받는다. 시험용이다. 인터넷에 둘 서버는 TLS 프록시 뒤에 두고 접근
키를 쓴다. `lampodesk-signal init`으로 키 파일을 만들고 `--keys`로 띄우면, 관리자가 발급한 연결 코드를 등록한
앱만 그 서버를 쓴다. 앱에서는 설정의 "연결 코드"에 넣거나 `lampodesk-agent ctl enroll`로 등록한다. 설치 순서와
키 운영은 `docs/server-deploy.md`에 있다.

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

## Linux 서버 설치

Ubuntu·Debian에서 `relay-server` 브랜치의 저장소를 열고 일반 사용자로 실행한다.

```bash
bash scripts/install-server.sh
```

집 서버 한 대에 두 서비스를 함께 두려면 첫 메뉴에서 Enter를 누른다. 설치기는 도메인, HTTPS 설정, 중계용 공인 IPv4 주소를 묻고 적용 전에 선택한 내용을 보여준다. [서버 배포와 포트포워딩](docs/server-deploy.md#대화형-설치)

## 설치 (Windows, 관리자 권한 불필요)

```
scripts\install.ps1                 # %LOCALAPPDATA%\Programs\lampodesk 에 복사
scripts\install.ps1 -AddToPath      # 사용자 PATH에 추가
scripts\install.ps1 -Autostart      # 로그인 시 호스트 자동 시작
scripts\install.ps1 -Uninstall
```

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
