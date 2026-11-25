# lampodesk

NAT 뒤의 PC를 원격으로 보고 조작하는 원격 데스크톱. Rust, WebRTC(P2P) 기반.

| 크레이트 | 실행 파일 | 역할 |
|---|---|---|
| `crates/host` | `lampodesk-host` | 화면 캡처 → 하드웨어 인코딩 → 송출, 입력 주입 |
| `crates/viewer` | `lampodesk-viewer` | 수신 → 디코딩 → 표시, 입력·클립보드·파일 송신 |
| `crates/signal` | `lampodesk-signal` | 호스트와 뷰어를 소개해 주는 시그널링 서버 |
| `crates/core`, `crates/proto` | – | 공용 코드와 통신 규격 |
| `crates/vt` | – | macOS VideoToolbox 디코더 |

## 빌드

```
cargo build --release
cargo test --workspace
```

- Windows: Visual Studio C++ 빌드 도구 필요.
- macOS: `xcode-select --install` 후 같은 명령. 뷰어가 대상이며, 호스트는 빌드만 되고 실행 시 "미구현"을 알린다.

## 실행

```
lampodesk-signal --listen 0.0.0.0:8443          # 공인 IP가 있는 서버에서
lampodesk-host info                              # 이 PC의 ID와 비밀번호
lampodesk-host                                   # 이 PC 공유 시작
lampodesk-viewer connect 123-456-789             # 다른 PC에서 접속 (비밀번호 입력)
```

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
- 인증 전에는 캡처, 인코딩, 입력 주입이 시작되지 않는다. 5분 안에 5번 실패하면 잠긴다.

## 알려진 한계

- 호스트는 Windows만 구현되어 있다. 하드웨어 H.264 인코더가 없는 PC에서는 동작하지 않는다.
- 호스트가 일반 권한으로 실행되므로 관리자 권한 창, UAC 창, 로그인 화면은 조작할 수 없다.
  (SYSTEM 서비스로 설치해야 해결된다.)
- macOS VideoToolbox 디코더는 타입 검사만 통과했고 실제 Mac에서 실행해 보지 않았다. 문제가 있으면
  `--software-decoder`로 소프트웨어 디코더를 쓴다.
- Windows 뷰어의 디코딩은 아직 CPU에서 한다(2560x1600에서 프레임당 약 8ms).
- 뷰어에 ID 입력 화면이 없어 명령행으로 접속한다.
