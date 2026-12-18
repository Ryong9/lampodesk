# 영상 송수신 진단용 WebRTC 의존성

저장소 루트의 `[patch.crates-io]`와 `Cargo.lock`이 두 라이브러리의 소스를 이 폴더에서 선택한다. 일반 빌드와 Windows 설치 파일 빌드 모두 같은 코드를 사용한다. 저장소 루트에서 `cargo build --workspace --locked`로 빌드한다.

| 크레이트 | 원본 | 원본 .crate SHA-256 |
|---|---|---|
| rtc-interceptor 0.21.1 | [webrtc-rs/rtc](https://github.com/webrtc-rs/rtc/tree/2a732df55ca4bcf26b80914fa0f570cfaf74cfcb/rtc-interceptor) | `43e7df85d7aacf6e3f69bb922a6c9f83b2a29461038d06285df7642206df64cf` |
| webrtc 0.21.1 | [webrtc-rs/webrtc](https://github.com/webrtc-rs/webrtc/tree/d658b5a803dd8dc389547450e245877310c9cbed) | `b621e736302bef784948cc8d8099fd0a8fdb5757693c80a344ffbe38c49387d2` |

각 패키지의 라이브러리 소스, 정규화한 Cargo.toml의 빌드 항목, MIT 및 Apache-2.0 라이선스를 포함한다. rtc-interceptor의 라이선스 파일은 같은 버전의 rtc 배포본에서 가져왔다.

## 수신 진단

- `webrtc/src/peer_connection/driver.rs`에서 직접 수신하거나 TURN에서 꺼낸 RTP 후보와 복호화 후 트랙 전달 결과를 관찰한다. 콜백에는 패킷 내용이나 기기 정보가 포함되지 않는다.
- 뷰어의 `kind=rx`는 SRTP 검사 전 후보 수, 오래되거나 중복된 RTP 거절, 그 밖의 SRTP 처리 오류, 트랙 전달과 실패 건수를 집계한다. rtc 0.21.1의 `SrtpHandler` 경고 형식에 의존하므로 버전 변경 시 로거 테스트와 함께 확인한다.
- `kind=nack`의 `post_srtp`는 복호화 후 NACK 처리기에 도착한 RTP 수다. `after_request`와 `after_retry`는 각각 최초 요청과 재요청 이후 도착한 해당 순번의 수다. 늦게 도착한 원본도 포함한다. 단계별 집계는 2초 구간 경계에서 어긋날 수 있다.

## 송신 진단

- Windows 호스트는 `pacing/sender.rs`의 `with_retry_priority()`를 켠다. 원본 RTP를 다시 보내는 현재 H.264 경로에서만 사용한다. 두 FIFO는 하나의 전송 예산과 합계 4,096패킷 한도를 공유한다. 두 큐가 모두 차 있으면 재전송 세 개 뒤 일반 영상 한 개를 보낸다. 재전송 큐는 최대 1,024개다.
- 같은 SSRC·RTP 시각·순번의 재전송은 대기 중에 합친다. 최근 방출 1,024건을 기준으로 40ms 이내 반복과 150ms 내 세 번째 전송을 억제한다. 뷰어의 60ms 재요청은 첫 방출과의 간격이 충분하면 통과한다. 별도 RTX 순번을 쓰게 되면 원본 순번에 맞춰 중복 판정을 갱신해야 한다.
- `VIDEO_NET event=retry_pacing`은 각 2초 구간에 방출된 일반 영상과 재전송의 최대 큐 대기 시간 및 중복 억제 건수를 기록한다. `cargo test --release --locked -p lampodesk-host windows_nack_timing_loopback -- --ignored --nocapture`는 223,171바이트 합성 키프레임의 첫 RTP 패킷을 요청해 호스트 NACK 처리 시작부터 UDP 쓰기 성공까지 측정한다.
- `rtc-interceptor/src/video_probe.rs`에 메타데이터 관찰 지점을 정의한다. `nack/responder.rs`와 `pacing/sender.rs`는 수신 보고, 재전송 및 패킷 방출·드롭을 전달한다.
- `webrtc/src/media_stream/track_local/static_sample.rs`와 `peer_connection/driver.rs`는 RTP 분할 수, 드라이버 오류, UDP 쓰기 결과를 전달한다. 수신 측 도착 여부는 뷰어 로그로 확인한다.
- Windows 호스트가 `crates/host/src/video/stats/network.rs`에서 관찰자를 등록한다. 영상과 입력 내용은 보관하지 않는다.

버전을 올릴 때는 두 패키지와 rtc를 함께 확인한다. 위 계측 지점을 새 원본에 적용하고 `cargo tree --locked -i rtc-interceptor`로 rtc와 호스트가 같은 타입을 사용하는지 확인한다. Windows에서 `cargo test --release --locked -p lampodesk-host --lib windows_sender_probe_loopback -- --ignored`로 패킷화부터 UDP 송신까지 검증한다.
