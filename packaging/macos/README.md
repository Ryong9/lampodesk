# macOS 앱과 디스크 이미지

## 준비

Rust와 Xcode 명령줄 도구, Python 3.9 이상이 있는 Mac에서 저장소 루트를 연다.
현재 Mac의 아키텍처로 빌드한다. Apple 개발자 계정과 공증은 사용하지 않는다.

## 첫 서명 설정

새 빌드 환경에서 한 번만 실행한다. 이미 이 Mac에서 만든 앱을 갱신하는 경우에는 원래 키체인을 사용한다.

```sh
python3 packaging/macos/signing.py
```

- 전용 키체인 `~/Library/Keychains/lampodesk-signing.keychain-db`에 코드 서명용 자체 서명 인증서와 개인키를 보관한다.
- 잠금 해제용 무작위 암호는 로그인 키체인의 `com.lampodesk.app.local-signing` 항목에 보관한다. 빌드가 서명을 마치면 전용 키체인을 잠근다.
- 같은 서명으로 업데이트하려면 전용 키체인과 로그인 키체인의 암호 항목을 모두 보존한다. 일반 빌드는 인증서를 새로 만들지 않는다. 기존 키체인이나 암호 항목이 남아 있으면 초기화 스크립트도 덮어쓰지 않는다.
- 시스템 인증서 신뢰 설정은 바꾸지 않는다. 개인키와 암호는 저장소와 설치 파일에 포함하지 않는다. 앱의 코드 서명에는 검증용 공개 인증서가 들어간다.

## 빌드

| 명령 | 결과 |
|---|---|
| `packaging/macos/build.py` | `target/macos/lampodesk.app` |
| `packaging/macos/build.py --dmg` | 앱 검증 후 `target/macos/lampodesk-<버전>-macos-<아키텍처>.dmg` 추가 생성 |
| `packaging/macos/test.py` | 시험용 HOME에서 앱 복사본의 실행·종료와 리소스 변조 감지 검사 |

컨트롤러, 에이전트, 뷰어는 모두 `Contents/MacOS`에 둔다. 앱 아이콘은 컨트롤러와 같은
`lampodesk-icon`에서 만든다. `CFBundleVersion`은 `lampodesk_buildinfo::VERSION`,
`CFBundleShortVersionString`은 `lampodesk_buildinfo::release()`에서 가져온다.

서명 순서는 에이전트, 뷰어, 마지막으로 앱 번들이다. 각 프로그램의 지정 요구 사항(Designated Requirement)은
아래 식별자와 서명 인증서 지문을 함께 검사한다. 빌드마다 바뀌는 실행 파일 해시는 조건에 넣지 않는다.

| 대상 | 식별자 |
|---|---|
| 컨트롤러와 앱 번들 | `com.lampodesk.app` |
| 에이전트 | `com.lampodesk.agent` |
| 뷰어 | `com.lampodesk.viewer` |

## 설치와 업데이트

1. 기존 컨트롤러와 에이전트, 뷰어를 종료한다. 에이전트는 컨트롤러의 설정에서 끌 수 있다.
2. DMG를 열고 `lampodesk.app`을 `Applications`로 끌어다 놓는다. 갱신 시 기존 앱을 같은 위치에서 교체한다.
3. 디스크 이미지를 추출하고 응용 프로그램 폴더에서 앱을 연다. 자체 서명 앱은 다른 Mac에서 Gatekeeper가 실행을 차단할 수 있다.
4. 첫 실행 안내에서 ‘자동 시작 켜기’를 선택하면 다음 로그인부터 에이전트가 실행된다. ‘나중에’나 Esc를 선택하면 다시 묻지 않는다. 이후에는 설정의 에이전트 항목에서 변경할 수 있다.
5. 원격 접속을 받는 Mac에서 시스템 설정의 개인정보 보호 및 보안으로 이동한다. 화면 기록은 화면 공유에, 손쉬운 사용은 원격 조작에 필요하다.

## 검증 범위

빌드 시 세 프로그램의 서명과 버전을 확인한다. DMG는 체크섬을 검사하고 읽기 전용으로 마운트한 뒤
앱 서명과 버전, `/Applications` 링크를 다시 확인한다. 실행 테스트는 임시 설정과 소켓으로 공유를 끄고
컨트롤러가 에이전트를 시작하는지, 뷰어가 기기 코드를 읽는지 확인한다.

실제 권한 유지 확인에는 같은 위치에 설치한 두 빌드와 사용자가 부여한 화면 기록·손쉬운 사용 권한이 필요하다.
첫 빌드에서 화면 공유와 원격 입력을 확인한 뒤 두 번째 빌드로 교체하고 두 기능이 재승인 없이 동작하는지 확인한다.
