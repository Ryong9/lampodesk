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
- 맥 뷰어에서 맥 호스트로, 어느 뷰어에서든 Windows 호스트로 보낼 때는 바꾸지 않는다.
- 통신 규격은 바뀌지 않는다. 같은 `Key` 메시지에 다른 USB 코드가 실린다.
- 구현 위치: `crates/viewer/src/input.rs`의 `in_the_place_on_a_mac`, `HeldKeys::update_on`.

## 시스템 키 가로채기

Windows 뷰어 전용이다. Windows 세션이 구현하고 Windows에서 확인한다.

**방식**

저수준 키보드 훅(`SetWindowsHookExW`, `WH_KEYBOARD_LL`)으로 시스템 키를 운영 체제보다 먼저 받아, 삼키고
(`1` 반환), 창이 받은 키와 같은 경로(`HeldKeys::update`)로 호스트에 보낸다.

**동작 조건**

- 뷰어 창이 포커스를 가지고 있고, 접속이 인증됐고, 보기 전용이 아닐 때만 가로챈다.
- 포커스를 잃을 때, 창을 최소화하거나 닫을 때, 세션이 끝날 때 훅을 푼다. 훅이 없는 동안의 동작은 지금과
  같다.
- 훅은 이벤트 루프 스레드에 건다. 그 스레드에 메시지 루프가 있어야 훅이 불린다.

**대상 키**

| 키 | 처리 |
|---|---|
| 왼쪽·오른쪽 Windows 키 | 삼키고 보냄. 삼키지 않으면 뗄 때 시작 메뉴가 열림 |
| Alt+Tab, Alt+Shift+Tab | Tab을 삼키고 보냄. Alt는 창이 이미 받아 보낸 상태 |
| Alt+Esc, Ctrl+Esc | Esc를 삼키고 보냄 |
| Alt+Space | Space를 삼키고 보냄 |
| Alt+F4 | 삼키지 않음. 뷰어 창을 닫는 길로 남김 |
| 전체 화면 단축키 | 삼키지 않음. 뷰어가 직접 처리 |
| Ctrl+Alt+Del, Windows+L | 가로챌 수 없음. Windows가 훅보다 먼저 처리 |

**주의**

- 훅 함수는 바로 돌아와야 한다. 오래 걸리면 Windows가 훅을 조용히 떼어 낸다. 훅 안에서는 키를 큐에 넣는
  일만 한다.
- 삼킨 키는 winit에 오지 않으므로, 눌림·반복·뗌을 훅이 직접 구분해 넘긴다. 삼킨 키의 뗌도 삼킨다.
- 다른 프로그램이 넣은 키(`LLKHF_INJECTED`)도 가로챈다. 뷰어 PC 자체를 원격으로 조종하면서 쓰는 경우가
  있다.
- 포커스를 잃을 때 `release_all`이 훅으로 보낸 키도 함께 떼어야 한다. 같은 `HeldKeys`를 쓰면 따로 할 일이
  없다.
- 끄는 방법을 둔다. 뷰어 도구 막대에 "시스템 키를 원격으로 보내기" 항목을 두고 기본값은 켬, 뷰어 설정
  (`crates/viewer/src/prefs.rs`)에 저장한다.

## macOS 뷰어

이번 범위에 넣지 않는다. 맥 뷰어에서도 Command+Tab, Command+Space는 macOS가 먼저 가져간다. 가로채려면
이벤트 탭과 손쉬운 사용 권한이 필요하다.

## 검증

- 단위 테스트: 수정 키 자리 맞춤(`a_pc_keyboard_has_command_where_a_mac_has_it`).
- Windows 뷰어에서 맥 호스트로: Alt+Tab으로 맥의 앱이 바뀌는지, Alt+C·Alt+V로 복사·붙여 넣기가 되는지,
  Windows 키를 눌러도 뷰어 PC의 시작 메뉴가 열리지 않는지.
- Windows 뷰어에서 Windows 호스트로: Alt+Tab이 원격 PC의 창을 바꾸는지, Windows 키가 원격 PC의 시작 메뉴를
  여는지.
- 뷰어 창이 포커스를 잃은 뒤: Alt+Tab과 Windows 키가 뷰어 PC에서 평소처럼 동작하는지, 원격 PC에 눌린 키가
  남지 않는지.
- 항목을 껐을 때: 지금과 같은지.

## 구현 현황

| 항목 | 상태 |
|---|---|
| 수정 키 자리 맞춤 | 구현. macOS에서 단위 테스트 통과. Windows 뷰어에서의 실제 확인은 남음 |
| 시스템 키 가로채기 (Windows 뷰어) | 설계만 있음 |
| macOS 뷰어 | 범위 밖 |

## 관련 문서

- [macos-host-design.md](macos-host-design.md): 맥 호스트의 키 주입
- [unified-app-design.md](unified-app-design.md): 뷰어 창
