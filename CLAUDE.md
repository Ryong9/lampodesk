# lampodesk 작업 규칙

이 저장소에서 작업하는 모든 세션(macOS, Windows)에 적용한다.

이 파일은 `git-workflow-rules` 브랜치에만 둔다. 개발 내용이 아니라 작업 방식이므로 `main`에 병합하지 않는다.
`main`과 개발 브랜치의 `.gitignore`가 `CLAUDE.md`, `CLAUDE.local.md`, `.claude/`를 무시하므로, 이 파일들은 그쪽
브랜치에서 커밋되지 않는다.

작업 폴더에 사본을 꺼내 두면 세션이 시작할 때 자동으로 읽는다. 작업을 시작할 때마다 다시 꺼내 최신으로 맞춘다.

```
git fetch origin
git show origin/git-workflow-rules:CLAUDE.md > CLAUDE.md
```

규칙을 고칠 때는 이 브랜치에 커밋을 더한다. 꺼내 둔 사본을 고쳐도 반영되지 않는다.

## Git 브랜치

- 개발은 `main`에서 새 브랜치를 만들어 진행한다. `main`에 직접 커밋하지 않는다.
- `main`의 새 커밋을 개발 브랜치로 가져올 때는 rebase를 쓴다. 개발 브랜치에 `main`을 merge하지 않는다.

  ```
  git fetch origin
  git rebase origin/main
  ```

- 개발 브랜치를 `main`에 넣을 때는 merge를 쓴다. 병합 커밋을 남기고(`--no-ff`), squash나 rebase로 넣지 않는다.

  ```
  git checkout main
  git merge --no-ff <브랜치>
  ```

- 여러 세션이 같은 개발 브랜치에서 작업할 수 있다.

## push

- 개발 브랜치에는 어느 세션이든 묻지 않고 push한다. push하기 전에 상대 세션의 커밋을 rebase로 받는다.

  ```
  git pull --rebase origin <브랜치>
  git push origin <브랜치>
  ```

- 개발 브랜치에 강제 push하지 않는다. 아래 "커밋 정리"에서 macOS 세션이 하는 한 번만 예외다.
- `main`의 병합과 push, `gh` 명령은 사용자가 그때그때 명시적으로 말했을 때만 실행한다.
- `main`에는 어떤 강제 push도 하지 않는다.
- `git-workflow-rules` 브랜치는 사용자가 규칙을 정한 뒤에만 고친다.

## 커밋 정리

개발 중의 커밋은 잘게 쌓아도 된다. `main`에 넣기 직전에 macOS 세션이 한 번 정리한다.

1. 기능이 끝나고 양쪽 세션의 확인이 끝난 뒤에 한다. 작업 도중에는 하지 않는다.
2. macOS 세션이 다른 세션에 올리지 않은 커밋이 없는지 먼저 확인한다.
3. 개발 브랜치를 최신 `main` 위로 rebase하고, 커밋을 기능·이슈 단위로 합친다. 서로 다른 이슈는 하나로
   뭉치지 않는다. 합쳐지는 커밋의 메시지에 있던 원인, 측정값은 새 메시지 본문에 옮긴다.
4. 빌드와 테스트를 다시 확인하고 `git push --force-with-lease`로 올린다. `--force`는 쓰지 않는다.
5. 다른 세션은 그 브랜치를 새로 받는다. 예전 커밋 위에서 작업을 이어가지 않는다.

   ```
   git fetch origin
   git checkout <브랜치>
   git reset --hard origin/<브랜치>
   ```

6. 사용자가 말하면 `main`에 병합한다.

## 커밋

- 커밋 메시지에 모델 이름이나 `Co-Authored-By` 줄을 넣지 않는다.
- 커밋 작성자는 저장소 로컬 설정(`git config user.name`, `user.email`)을 쓴다.
- 커밋 하나는 그 자체로 빌드되어야 한다.

## 검증

- Windows 전용 코드(`crates/host/src/video/win`, `crates/host/src/input/win.rs` 등)는 Windows에서, macOS 전용
  코드(`crates/vt` 등)는 macOS에서 빌드와 테스트를 확인한다.
- 공용 코드(`crates/core`, `crates/proto`, `crates/control`, 세션 코드)를 바꾼 브랜치는 양쪽에서 확인한 뒤
  `main`에 병합한다. 한쪽에서 확인하지 못한 것은 그렇다고 적는다.
- 프로토콜(`crates/proto`의 메시지 정의, `PROTOCOL_VERSION`, 인증 방식, 데이터 채널 이름)은 사용자 확인 없이
  바꾸지 않는다.

## 비밀

- 접속 비밀번호, 시그널링 토큰, TURN 자격 증명을 채팅, 로그 요약, 커밋, 문서에 적지 않는다.
- 뷰어의 비밀번호 입력은 사용자가 직접 한다. 세션이 대신 입력하지 않는다.

## 문서

- 설계와 계획은 `docs/`에 둔다. 구조를 바꾸는 작업은 해당 문서의 "구현 현황"을 함께 고친다.
