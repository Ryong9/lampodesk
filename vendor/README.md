# Windows 송신 진단용 WebRTC 의존성

저장소 루트의 `[patch.crates-io]`와 `Cargo.lock`이 두 라이브러리의 소스를 이 폴더에서 선택한다. 일반 빌드와 Windows 설치 파일 빌드 모두 같은 코드를 사용한다. 저장소 루트에서 `cargo build --workspace --locked`로 빌드한다.

| 크레이트 | 원본 | 원본 .crate SHA-256 |
|---|---|---|
| rtc-interceptor 0.21.1 | [webrtc-rs/rtc](https://github.com/webrtc-rs/rtc/tree/2a732df55ca4bcf26b80914fa0f570cfaf74cfcb/rtc-interceptor) | `43e7df85d7aacf6e3f69bb922a6c9f83b2a29461038d06285df7642206df64cf` |
| webrtc 0.21.1 | [webrtc-rs/webrtc](https://github.com/webrtc-rs/webrtc/tree/d658b5a803dd8dc389547450e245877310c9cbed) | `b621e736302bef784948cc8d8099fd0a8fdb5757693c80a344ffbe38c49387d2` |

각 패키지의 라이브러리 소스, 정규화한 Cargo.toml의 빌드 항목, MIT 및 Apache-2.0 라이선스를 포함한다. rtc-interceptor의 라이선스 파일은 같은 버전의 rtc 배포본에서 가져왔다.

## 로컬 변경

- `rtc-interceptor/src/video_probe.rs`에 메타데이터 관찰 지점을 정의한다. `nack/responder.rs`와 `pacing/sender.rs`는 수신 보고, 재전송 및 패킷 방출·드롭을 전달한다.
- `webrtc/src/media_stream/track_local/static_sample.rs`와 `peer_connection/driver.rs`는 RTP 분할 수, 드라이버 오류, UDP 쓰기 결과를 전달한다. 수신 측 도착 여부는 뷰어 로그로 확인한다.
- Windows 호스트가 `crates/host/src/video/stats/network.rs`에서 관찰자를 등록한다. 영상과 입력 내용은 보관하지 않는다.

버전을 올릴 때는 두 패키지와 rtc를 함께 확인한다. 위 계측 지점을 새 원본에 적용하고 `cargo tree --locked -i rtc-interceptor`로 rtc와 호스트가 같은 타입을 사용하는지 확인한다. Windows에서 `cargo test --release --locked -p lampodesk-host --lib windows_sender_probe_loopback -- --ignored`로 패킷화부터 UDP 송신까지 검증한다.
