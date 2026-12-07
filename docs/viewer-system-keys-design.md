# 뷰어의 시스템 키 전달 설계

## 목적

뷰어 창에서 누른 Alt+Tab, Windows 키 같은 시스템 키를 원격 PC로 보낸다. 지금은 뷰어가 도는 PC의 운영
체제가 이 키들을 먼저 가져가서 원격 PC에 닿지 않는다.

## 현재 상태

- 뷰어는 winit이 창에 전달한 키만 호스트로 보낸다(`crates/viewer/src/app.rs`의 `KeyboardInput`).
- Windows는 Alt+Tab, Alt+Esc, Ctrl+Esc, Windows 키와 그 조합을 창에 전달하지 않고 스스로 처리한다. 그래서
  Windows 뷰어에서 이 키들을 누르면 뷰어 PC의 창이 바뀌거나 시작 메뉴가 열린다.
- 창이 포커스를 잃으면 뷰어는 누르고 있던 키를 모두 뗀 것으로 보낸다(`release_all`).
- 맥 호스트에 접속한 Windows 뷰어에서 Alt+Tab을 눌러도 맥의 앱 전환(Command+Tab)이 되지 않는다는 것이
  사용자 확인으로 드러났다(2026-12-07).

## 수정 키 자리 맞춤

PC 키보드와 맥 키보드는 스페이스 바 왼쪽의 순서가 다르다.

| 키보드 | 스페이스 바 왼쪽의 순서 |
|---|---|
| PC | Control, Windows, Alt |
| 맥 | Control, Option, Command |

맥 호스트는 이름을 기준으로 받는다. USB의 GUI 키(Windows 키)가 Command, Alt가 Option이다. 이름대로 보내면
PC 키보드의 Alt+Tab은 Option+Tab이 되어 아무 일도 일어나지 않는다.

뷰어의 키보드가 PC 배열이고 호스트가 macOS이면, 뷰어가 Alt와 Windows 키를 서로 바꿔 보낸다. 자리 기준이다.

| PC 키보드에서 누른 키 | 맥 호스트가 받는 키 |
|---|---|
| Alt (왼쪽, 오른쪽) | Command (왼쪽, 오른쪽) |
| Windows (왼쪽, 오른쪽) | Option (왼쪽, 오른쪽) |
| Control, Shift | 그대로 |
| 한/영 (오른쪽 Alt 자리인 키보드 포함) | 한/영 (LANG1). 바꾸지 않음 |

- Alt+Tab은 Command+Tab, Alt+C는 Command+C가 된다.
- 뗌과 반복은 누를 때 고른 키를 그대로 쓴다.

반대 방향은 이름 기준이고, 오른쪽 Command만 한/영으로 보낸다(사용자 결정, 2026-12-07). 뷰어의 키보드가 맥
배열이고 호스트가 macOS가 아닐 때의 대응이다(`for_the_host`, `from_a_mac_to_a_pc`).

| 맥 키보드에서 누른 키 | Windows 호스트가 받는 키 |
|---|---|
| Control (왼쪽, 오른쪽) | Ctrl (왼쪽, 오른쪽) |
| Option (왼쪽, 오른쪽) | Alt (왼쪽, 오른쪽) |
| 왼쪽 Command | 왼쪽 Windows 키 |
| 오른쪽 Command | 한/영 (USB LANG1, `0x07_0090`). 한국어 PC 키보드에서 스페이스 바 오른쪽 자리 |
| Shift, 그 밖의 키 | 그대로 |

- Alt+Tab은 Option+Tab, Alt+F4는 Option+F4, Alt+Space는 Option+Space다. macOS는 Option 조합을 가져가지 않는다.
- 복사는 Control+C다. Windows에서 쓰는 조합 그대로다.
- 왼쪽 Command를 눌렀다 떼면 시작 메뉴가 열린다.
- 오른쪽 Command는 누를 때마다 한/영 전환이다. 누르고 있어도 한 번만 보낸다. 맥에서 수정 키는 반복되지 않지만,
  반복이 오더라도 다른 키를 대신하는 한/영 키의 반복은 보내지 않는다. PC 키보드에 따로 있는 한/영 키(Lang1)는
  전처럼 Windows 호스트로 반복까지 그대로 간다.
- 오른쪽 Command를 다른 키와 함께 누르면 한/영 전환과 그 키 입력이 된다. 조합에는 왼쪽 Command를 쓴다.

**대응을 정한 경과**

같은 날 세 번 바뀌었다.

| 대응 | 내용 | 바꾼 이유 |
|---|---|---|
| 쓰임 기준 | Command를 Control로, Control을 Windows 키로 | 사용자가 자리 기준으로 정함 |
| 자리 기준 | Option을 Windows 키로, 왼쪽 Command를 Alt로 | Alt+Tab이 Command+Tab이 되는데, macOS가 그 조합을 창보다 먼저 가져가 맥의 앱 전환이 됨(사용자가 실제 접속에서 확인). Command+Space도 같음 |
| 이름 기준 (지금) | Option은 Alt, 왼쪽 Command는 Windows 키 | 해당 없음 |

PC 키보드에서 맥 호스트로 가는 방향은 자리 기준 그대로다. 그 방향에서는 Windows 뷰어가 Alt+Tab을 가로챌 수
있어서(아래 "시스템 키 가로채기") 문제가 없다.

**알려진 한계**

- Windows 키+Tab(작업 보기)과 Windows 키+Space는 보낼 수 없다. Command+Tab과 Command+Space는 macOS가 먼저
  가져가서 뷰어에 오지 않는다("macOS 뷰어" 참고).
- PC 키보드와 자리가 한 칸 다르다. Alt+Tab을 누를 때 스페이스 바 바로 옆(Command)이 아니라 그 옆의 Option을 누른다.
- Caps Lock을 입력 소스 전환에 쓰는 설정(한국어 맥 키보드의 한/A 키)은 실제 키로 확인하지 못했다. 시험한 맥은
  Caps Lock을 다른 키로 바꿔 쓰고 있고, 이 전환은 키보드 드라이버가 처리해서 넣은 이벤트로는 재현되지 않는다.
  입력 소스가 바뀌기만 하면 아래 "맥의 입력 소스 전환"이 한/영을 보내므로 동작할 것으로 본다.
- 맥 뷰어의 Caps Lock은 지금 호스트로 가지 않는다. winit의 macOS 표에 Caps Lock의 스캔 코드가 없어 USB 코드로
  바꾸지 못한다. 이번 변경과 무관하게 전부터 그랬다.
- 전체 화면 단축키(Ctrl+Cmd+F)를 누르면 F 앞의 Control과 Command가 호스트에 먼저 간다. 왼쪽 Command면 Ctrl과
  Windows 키를 눌렀다 뗀 것이 되어 아무 일도 없고, 오른쪽 Command면 한/영이 한 번 바뀐다.

**맥의 입력 소스 전환**

맥에서 입력 소스를 바꾸는 키는 뷰어 창에 오지 않는다. macOS가 시스템 단축키로 먼저 처리한다. 창에 키 이벤트를
적는 시험 창으로 확인했다(2026-12-07): F13, 오른쪽 Command, 오른쪽 Option은 창에 왔고, "이전 입력 소스 선택"에
걸려 있는 F18은 입력 소스만 바꾸고 창에는 오지 않았다. Karabiner 같은 도구로 오른쪽 Command를 그 키로 바꿔 둔
맥에서는 오른쪽 Command도 뷰어에 오지 않는다.

그래서 키 대신 결과를 본다. 입력 소스가 바뀌면 시스템이 프로그램들에 알리고(권한 불필요), 뷰어는 그것을 한/영
키를 한 번 누른 것으로 보고 호스트에 LANG1을 눌렀다 뗀 것으로 보낸다(`crates/viewer/src/input_source.rs`,
`App::input_source_changed`). 어떤 키로 바꾸든 통한다: 다른 키로 바꿔 둔 오른쪽 Command, Caps Lock, Control+Space.

- 뷰어 창이 키보드를 가지고 있고, 접속이 인증됐고, 보기 전용이 아닐 때만 보낸다.
- 창이 키보드를 얻은 뒤 0.5초 안의 변화는 보내지 않는다. 창마다 입력 소스를 기억하는 설정에서는 창이 앞으로 올
  때 시스템이 스스로 바꾸기 때문이다.
- 시스템은 한 번의 변화를 두 번 알리기도 한다. 지금 입력 소스의 이름이 직전과 다를 때만 변화로 친다.
- 맥과 호스트의 한/영 상태를 맞추지는 않는다. 누를 때마다 양쪽이 한 번씩 바뀐다. 호스트에 무엇이 입력되는지는
  호스트의 상태만 따른다.
- 호스트가 맥이어도 같다. 맥 뷰어에서 맥 호스트의 입력 소스를 바꿀 방법이 전에는 없었다.
- 한 맥 안에서 뷰어와 호스트를 같이 띄우고 입력을 허용하면 서로 되먹인다(호스트가 입력 소스를 바꾸면 뷰어가
  다시 한/영을 보낸다). 시험할 때만 생기는 경우다.
- Control+Space처럼 수정 키가 낀 단축키로 바꾸면, 그 수정 키를 누른 채로 한/영이 호스트에 간다. Windows 호스트가
  그때도 전환하는지는 확인하지 못했다.

- 키보드가 호스트와 같은 배열이면(PC → Windows, 맥 → 맥) 수정 키는 아무것도 바꾸지 않는다.
- 통신 규격은 바뀌지 않는다. 같은 `Key` 메시지에 다른 USB 코드가 실린다.
- 구현 위치: `crates/viewer/src/input.rs`의 `in_the_place_on_a_mac`, `from_a_mac_to_a_pc`, `HeldKeys::update_on`.

## 시스템 키 가로채기

Windows 뷰어 전용이다. Windows 세션이 구현하고 Windows에서 확인한다.

**방식**

저수준 키보드 훅(`SetWindowsHookExW`, `WH_KEYBOARD_LL`)으로 시스템 키를 운영 체제보다 먼저 받아, 삼키고
(`1` 반환), 창이 받은 키와 같은 경로(`HeldKeys::update`)로 호스트에 보낸다. 구현 위치:
`crates/viewer/src/system_keys.rs`.

- 훅은 전용 스레드(`system-keys`)에 걸고, 그 스레드는 메시지 루프만 돈다. 훅이 불리는 것은 훅을 건 스레드의
  메시지 루프 안이고, 그 스레드가 바로 답하지 못하면 Windows가 키를 그냥 넘기고 훅을 조용히 떼어 낸다.
  이벤트 루프 스레드는 전체 화면 전환, 그리기, 파일 대화 상자로 막힐 수 있다.
- 훅은 키를 `UiEvent::SystemKey`로 이벤트 루프에 넘기기만 한다. 보내는 일은 이벤트 루프가 한다.
- 뷰어는 Windows에서 winit의 raw input 등록을 끈다(`listen_device_events(DeviceEvents::Never)`, `app.rs`의
  `event_loop`). 키보드 raw input을 등록한 프로세스의 창이 맨 앞에 있으면 Windows가 저수준 훅을 부르지 않는다.
  winit은 기본으로 등록하므로, 이것을 끄기 전에는 뷰어 창이 맨 앞일 때 훅이 한 번도 불리지 않았다
  (2026-12-07, Windows 11 26300에서 확인). 뷰어는 장치 이벤트를 쓰지 않는다.

**동작 조건**

- 설정이 허락하고(아래 "설정"), 뷰어 창이 포커스를 가지고 있고, 접속이 인증됐고, 보기 전용이 아닐 때만
  가로챈다. 훅 안에서도 뷰어 창이 맨 앞인지 다시 본다.
- 포커스를 잃을 때, 창을 최소화하거나 닫을 때, 전체 화면을 나갈 때(기본 설정), 세션이 끝날 때 훅을 푼다.
  훅이 없는 동안의 동작은 지금과 같다.

**대상 키**

| 키 | 처리 |
|---|---|
| 왼쪽·오른쪽 Windows 키 | 삼키고 보냄. 삼키지 않으면 뗄 때 시작 메뉴가 열림 |
| Alt+Tab, Alt+Shift+Tab | Tab을 삼키고 보냄. Alt는 창이 이미 받아 보낸 상태 |
| Alt+Esc, Ctrl+Esc | Esc를 삼키고 보냄. Ctrl+Shift+Esc도 같은 규칙으로 원격으로 감 |
| Alt+Space | Space를 삼키고 보냄 |
| Alt+F4 | 삼키지 않음. 뷰어 창을 닫는 길로 남김 |
| 전체 화면 단축키 | 삼키지 않음. 뷰어가 직접 처리 |
| Ctrl+Alt+Del, Windows+L | 가로챌 수 없음. Windows가 훅보다 먼저 처리 |

**주의**

- 훅 함수는 바로 돌아와야 한다. 오래 걸리면 Windows가 훅을 조용히 떼어 낸다. 훅 안에서는 키를 넘기는
  일만 한다.
- 삼킨 키는 winit에 오지 않으므로, 눌림·반복·뗌을 훅이 직접 구분해 넘긴다. 한번 삼킨 키는 뗄 때까지 반복과
  뗌도 삼킨다. Alt를 먼저 떼도 Tab의 뗌은 훅이 받는다.
- 훅이 넘긴 키는 창의 입력 큐에 있는 키를 앞지를 수 있다(Alt보다 Tab이 먼저). 그래서 훅은 그때 Windows가
  눌린 것으로 아는 Ctrl·Alt·Shift(좌우)를 함께 넘기고, 이벤트 루프는 호스트에 아직 보내지 않은 수정 키를
  먼저 보낸다.
- 포커스를 잃은 뒤에 도착한 눌림은 보내지 않는다. 호스트에 눌린 채로 남기 때문이다. 뗌은 보낸다.
- 다른 프로그램이 넣은 키(`LLKHF_INJECTED`)도 가로챈다. 뷰어 PC 자체를 원격으로 조종하면서 쓰는 경우가
  있다.
- 포커스를 잃을 때 `release_all`이 훅으로 보낸 키도 함께 떼어야 한다. 같은 `HeldKeys`를 쓰면 따로 할 일이
  없다.

**설정**

Windows 뷰어의 도구 막대에 "시스템 키" 버튼을 둔다. 누를 때마다 아래 순서로 바뀌고, 뷰어 설정
(`viewer-window.toml`의 `system_keys`, `crates/viewer/src/prefs.rs`)에 저장된다.

| 버튼 | 값 | 가로채는 때 |
|---|---|---|
| 시스템 키: 전체 화면에서 (기본값) | `fullscreen` | 전체 화면일 때만. 창 모드에서는 뷰어 PC의 키로 남음 |
| 시스템 키: 항상 | `always` | 창 모드에서도 |
| 시스템 키: 보내지 않음 | `never` | 가로채지 않음. 예전과 같음 |

기본값을 전체 화면에서만으로 둔 것은 사용자 요청이다(2026-12-07). 창 모드에서는 뷰어 PC의 다른 창으로
Alt+Tab 할 수 있어야 하고, 전체 화면은 원격 PC만 보이므로 그쪽으로 보낸다.

## 눌린 채 남는 키

맥 호스트를 조종할 때 Command가 가끔 씹히거나 눌린 채로 남는다는 사용자 보고가 있었다(2026-12-07). 코드에서
찾은 원인 가운데 Windows 뷰어 쪽 두 가지를 고쳤다. 놓친 뗌을 찾는 방식은 맥 세션의 리뷰(같은 날)를 받아
바꿨다.

- 뷰어 창이 키보드를 얻는 순간, 호스트에는 아무 키도 눌리지 않은 것으로 한다. 그 전부터 누르고 있던 키는
  다시 눌러야 호스트로 간다(사용자 결정, 2026-12-07).
  - winit은 Windows에서 창이 키보드를 얻을 때, 그때 눌려 있던 키마다 가짜 눌림(`is_synthetic`)을 만든다.
    뷰어는 이것을 보내지 않는다. 그 키의 뗌이 다른 곳(Windows 키 메뉴, 다른 창)으로 가면 호스트에 눌린
    채로 남기 때문이다. 비밀번호를 치고 누른 Enter가 접속하자마자 원격으로 가던 것도 이것으로 없어졌다.
  - 그래서 Ctrl을 누른 채 들어와 바로 C를 누르면 호스트에는 `c`가 간다. Ctrl을 다시 누르면 된다. 맥 세션
    리뷰는 이것을 고칠 문제로 짚었다. 들어올 때 눌려 있던 Ctrl·Shift·Alt를 다음 키 앞에 보내는 방식도
    만들어 봤으나, 규칙이 하나인 쪽이 덜 헷갈린다는 사용자 판단으로 넣지 않았다.
- 보안 화면(Ctrl+Alt+Del, 잠금, UAC)으로 넘어가면 키의 뗌이 그쪽으로 가고, 창이 포커스를 잃었다는 알림이
  오지 않을 수 있다. 그래서 호스트에 눌린 키나 버튼이 있는 동안 250ms마다 뷰어 창이 여전히 맨
  앞인지(`GetForegroundWindow`, `system_keys::in_front`) 보고, 아니면 모두 뗀다(`release_all`).
  - 처음에는 수정 키마다 키보드 상태를 두 번 연달아 묻는 방식(`LetGo`)이었다. 맥 세션 리뷰에서 문제가
    나왔다. 두 번 묻는 사이에 같은 키를 다시 누르고 떼면 큐에 남은 V보다 Ctrl 뗌이 먼저 갈 수 있었다.
    Windows 키, 일반 키, 마우스 버튼은 다루지 못했다. 수정 키를 표로 고정해 둔 것도 문제였다.
  - 창이 맨 앞이 아니면 키보드는 이미 다른 곳에 있으므로, 일찍 떼어도 큐에 남은 키의 뜻이 바뀌지 않는다.
  - 창이 맨 앞인 채로 뗌만 사라지는 경우는 이 방식으로 잡지 못한다. 그런 경로는 찾지 못했다.

맥 호스트 쪽 원인도 재현해 고쳤다. 시스템에 묻는 수정 키 상태가 방금 보낸 Command를 아직 반영하지 않아,
화살표·F키 뒤에 되돌리는 값(`crates/host/src/input/mac.rs`의 `restore_flags`)과 Command를 뗀 직후에 보내는
마우스 이동이 Command를 다시 눌린 상태로 만들거나 풀었다. 측정값과 고친 방식은
[macos-host-design.md](macos-host-design.md)의 "입력 주입"과 "늦게 반영되는 수정 키 상태"에 있다.

## macOS 뷰어

이번 범위에 넣지 않는다. 맥 뷰어에서도 Command+Tab, Command+Space는 macOS가 먼저 가져간다. 가로채려면
이벤트 탭과 손쉬운 사용 권한이 필요하다.

## 검증

| 항목 | 결과 (2026-12-07) |
|---|---|
| 단위 테스트: 수정 키 자리 맞춤(`a_pc_keyboard_has_command_where_a_mac_has_it`) | Windows에서도 통과 |
| 단위 테스트: 맥 키보드의 대응(`a_mac_keyboard_is_sent_to_a_pc_by_name_with_the_right_command_for_hangul`), 오른쪽 Command의 반복(`the_right_command_held_is_one_press_of_the_hangul_key_on_a_pc`) | macOS에서 통과. Windows에서는 확인 전 |
| 맥 뷰어 → Windows 호스트(자리 기준이던 빌드): 왼쪽 Command+Tab이 맥의 앱 전환이 되고 호스트에 가지 않음 | 사용자 확인. 이 때문에 이름 기준으로 바꿈 |
| 맥의 창이 받는 키: F13, 오른쪽 Command, 오른쪽 Option은 도착, 입력 소스 단축키(F18)는 미도착 | macOS에서 시험 창으로 확인 |
| 단위 테스트: 입력 소스 변화를 보내는 조건, 두 번 알림을 한 번으로 치기(`input_source::tests`) | macOS에서 통과 |
| 맥 뷰어(한 맥 안의 시험용 호스트에 접속): 뷰어 창이 앞일 때 입력 소스를 바꾸면 한/영을 한 번씩 보냄 | macOS에서 확인(debug 로그). 세 번 바꿔 세 번 |
| 같은 시험: 다른 앱이 앞일 때 입력 소스를 바꾸면 보내지 않음 | macOS에서 확인. 다섯 번 바꿔 0번 |
| 같은 시험: 창이 막 앞으로 온 직후 0.5초 안의 변화 | 단위 테스트로만 확인. 실제 창 전환으로는 재지 못함 |
| 맥 뷰어 → Windows 호스트: 오른쪽 Command(또는 맥의 입력 소스 전환 키)로 한/영 전환 | 확인 전 (Windows 세션) |
| 맥 뷰어 → Windows 호스트: Option+Tab으로 창 전환, Option+F4로 창 닫기, 왼쪽 Command로 시작 메뉴, Control+C·V로 복사·붙여 넣기 | 확인 전 |
| 단위 테스트: 가로챌 키와 반복·뗌(`system_keys::tests`), 설정 저장(`prefs::tests`) | Windows에서 통과 |
| Windows 뷰어 → 맥 호스트: Alt+Tab, Alt+Shift+Tab으로 맥의 앱이 바뀜 | 사용자 확인 |
| Windows 뷰어 → 맥 호스트: Alt+C·Alt+V로 복사·붙여 넣기 | 사용자 확인 |
| Windows 뷰어 → 맥 호스트: Windows 키에 뷰어 PC의 시작 메뉴가 열리지 않음 | 사용자 확인 |
| Windows 뷰어 → 맥 호스트: Alt+Space | 사용자 확인 |
| Windows 뷰어 → 맥 호스트: 한/영 키 | 뷰어가 `AltRight`(`HangulMode`)를 받아 LANG1(`0x070090`)로 보냄. 누를 때마다 눌림·뗌 한 쌍, 반복 없음 (debug 로그) |
| 뷰어 창이 포커스를 잃은 뒤: Alt+Tab과 Windows 키가 뷰어 PC에서 평소처럼 동작, 원격에 눌린 키가 남지 않음 | 사용자 확인 |
| 설정: 창 모드에서는 뷰어 PC의 Alt+Tab, "항상"이면 원격으로 | 사용자 확인 |
| Windows 뷰어 → 맥 호스트: 비밀번호를 치고 누른 Enter가 원격으로 가지 않음 | 확인(debug 로그) |
| Windows 뷰어 → 맥 호스트: Ctrl을 누른 채 뷰어로 들어와 C를 누르면 `c`, Ctrl을 다시 누르면 Ctrl+C | 확인(debug 로그). Alt(Command)+C, Ctrl을 누른 채 들어온 눌림을 보내지 않고, 다시 누른 Alt는 보냄 |
| Windows 뷰어 → 맥 호스트: Alt+Tab으로 들어온 직후 입력 | 확인(debug 로그). 들어올 때 눌려 있던 Alt를 다섯 번 모두 보내지 않음 |
| Windows 뷰어 → 맥 호스트: Ctrl+C 뒤 바로 Ctrl+V 반복 | 확인(debug 로그). Command·Ctrl의 눌림과 뗌이 모두 짝을 이룸 |
| Windows 뷰어 → 맥 호스트: Ctrl+Alt+Del로 보안 화면에 갔다 오면 호스트에 Command가 남지 않음 | 확인 못 함. 창이 자리를 비운 두 번 모두 포커스 잃음 알림이 와서 `release_all`이 처리했고, 맨 앞 확인은 나서지 않음. 어느 쪽이 Ctrl+Alt+Del이었는지 로그로 구분되지 않음 |
| Windows 뷰어 → 맥 호스트: Windows+L로 잠갔다 돌아온 뒤 글자 입력 | 확인 못 함. 위와 같음 |
| Windows 뷰어: UAC 프롬프트 | 확인 못 함 |
| 접속 없이(파일 재생) 뷰어 창이 맨 앞일 때 넣은 Alt+Tab, Windows 키를 훅이 삼키고 창이 바뀌지 않음 | 확인 |
| Windows 뷰어 → Windows 호스트: Alt+Tab이 원격 PC의 창을 바꾸는지, Windows 키가 원격 시작 메뉴를 여는지 | 확인 못 함. 접속할 다른 Windows 호스트가 없었음 |
| macOS 빌드 | 뷰어 빌드 경고 없음, 단위 테스트 통과(이전부터 실패하던 `media_keys_land_on_the_consumer_page` 제외). 파일 재생(`play`)으로 뷰어 창 실행 확인. 접속한 세션에서의 확인은 하지 않음. "눌린 채 남는 키"의 뷰어 변경(d6e01db)도 macOS에서 빌드와 단위 테스트 통과(Windows 전용 동작은 macOS에서 꺼져 있음) |

## 구현 현황

| 항목 | 상태 |
|---|---|
| 수정 키 자리 맞춤 (PC 키보드 → 맥 호스트) | 구현. macOS와 Windows에서 단위 테스트 통과. Windows 뷰어 → 맥 호스트 사용자 확인 |
| 수정 키 대응 (맥 키보드 → Windows 호스트) | 구현. 이름 기준에 오른쪽 Command만 한/영(2026-12-07). macOS에서 단위 테스트 통과. 실제 접속과 Windows 빌드는 확인 전 |
| 맥의 입력 소스 전환을 한/영으로 (맥 뷰어) | 구현. macOS에서 뷰어가 보내는 것까지 확인. Windows 호스트가 받아 전환하는지는 확인 전 |
| 시스템 키 가로채기 (Windows 뷰어) | 구현(`crates/viewer/src/system_keys.rs`). 기본은 전체 화면에서만. 맥 호스트로 사용자 확인. Windows 호스트로는 확인 못 함 |
| 눌린 채 남는 키 (Windows 뷰어) | 구현. 창이 키보드를 얻을 때의 가짜 눌림은 보내지 않음. 창이 맨 앞이 아니게 되면 모두 뗌. 단위 테스트 통과. 맥 호스트로 들어올 때의 키와 반복 입력은 확인, 보안 화면은 확인 못 함 |
| 눌린 채 남는 키 (맥 호스트) | 재현 후 수정(`crates/host/src/input/mac.rs`의 `LetGo`, `restored`). macOS에서 수정 전후 측정, Windows 뷰어 → 맥 호스트 사용자 확인 |
| macOS 뷰어 | 범위 밖 |

## 관련 문서

- [macos-host-design.md](macos-host-design.md): 맥 호스트의 키 주입
- [unified-app-design.md](unified-app-design.md): 뷰어 창
