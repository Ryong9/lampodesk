use super::*;
use crate::video::EncodedFrame;

fn monitors() -> Vec<DisplayRect> {
    vec![
        DisplayRect { left: 0, top: 0, width: 1920, height: 1080 },
        DisplayRect { left: -1280, top: 30, width: 1280, height: 1024 },
    ]
}

fn frame(keyframe: bool, capture_us: u64) -> VideoEvent {
    VideoEvent::Frame(EncodedFrame {
        data: vec![],
        keyframe,
        capture_us,
        #[cfg(windows)]
        enqueued: None,
    })
}

#[test]
fn selection_requires_a_current_list_and_an_attached_monitor() {
    let c = VideoControl::new(Default::default());
    let mut list = Displays::new(0);
    let first = list.select(0, monitors(), &c).unwrap();
    assert_eq!((first.active, first.displays[1].width), (1, 1280));
    for invalid in [1, 3, u32::MAX] {
        assert_eq!(list.select(invalid, monitors(), &c).unwrap().active, 1);
    }
    let mut changed = monitors();
    changed[1].width = 800;
    assert_eq!(list.select(2, changed.clone(), &c).unwrap().active, 1);
    assert!(!c.stopped());
    assert!(list.select(2, changed, &c).is_none());
    assert!(list.switching() && c.stopped());
    assert_eq!(c.next_display.load(Ordering::Relaxed), 2);
}

#[test]
fn a_switch_keeps_the_session_and_reports_only_the_new_keyframe() {
    let c = VideoControl::new(Default::default());
    let mut order = Vec::new();
    let mut output = Vec::new();
    drive(
        VideoSettings { fps: 120, display: 0, constant_rate: false },
        c.clone(),
        |e| output.push(e),
        |s, control, emit| {
            assert!(Arc::ptr_eq(&c, &control));
            assert_eq!(s.fps, 120);
            order.push(s.display);
            assert_eq!(control.display_rect(), DisplayRect::default());
            control.set_display_rect(monitors()[s.display]);
            match order.len() {
                1 => {
                    emit(frame(true, 1));
                    control.next_display.store(2, Ordering::Release);
                    emit(frame(false, 2));
                }
                2 => {
                    assert_eq!(control.display_rect().left, -1280);
                    emit(frame(false, 3));
                    emit(frame(true, 4));
                    control.next_display.store(1, Ordering::Release);
                }
                3 => {
                    emit(frame(true, 5));
                    control.stop();
                }
                _ => panic!("unexpected reopen"),
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(order, [0, 1, 0]);
    assert!(matches!(
        output.as_slice(),
        [
            VideoEvent::Frame(_),
            VideoEvent::DisplayChanged { index: 1, capture_us: 4 },
            VideoEvent::Frame(_),
            VideoEvent::DisplayChanged { index: 0, capture_us: 5 },
            VideoEvent::Frame(_),
        ]
    ));
}

#[test]
fn failed_open_restores_the_previous_capture_once() {
    let mut order = Vec::new();
    let mut changed = None;
    drive(
        VideoSettings { fps: 60, display: 0, constant_rate: false },
        VideoControl::new(Default::default()),
        |e| {
            if let VideoEvent::DisplayChanged { index, .. } = e {
                changed = Some(index);
            }
        },
        |s, c, emit| {
            order.push(s.display);
            match order.len() {
                1 => c.next_display.store(2, Ordering::Release),
                2 => {
                    assert!(!c.stopped());
                    c.opening_until_us.store(1, Ordering::Relaxed);
                    assert!(c.stopped());
                    anyhow::bail!("unplugged");
                }
                3 => {
                    emit(frame(true, 42));
                    c.stop();
                }
                _ => panic!("reopening forever"),
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(changed, Some(0));
    assert_eq!(order, [0, 1, 0]);
}

#[test]
fn closing_a_session_wins_over_a_simultaneous_switch() {
    let mut opened = 0;
    drive(
        VideoSettings { fps: 60, display: 0, constant_rate: false },
        VideoControl::new(Default::default()),
        |_| panic!("no picture after shutdown"),
        |_, c, emit| {
            opened += 1;
            c.next_display.store(2, Ordering::Release);
            c.stop();
            emit(frame(true, 7));
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(opened, 1);
}

#[cfg(windows)]
#[test]
#[ignore = "captures two real Windows displays without saving pictures or sending input"]
fn windows_switch_monitors_during_capture() {
    let screens = layout();
    assert!(screens.len() >= 2, "requires two active Windows displays");
    let control = VideoControl::new(Arc::new(std::sync::atomic::AtomicU64::new(5_400_000)));
    let mut list = Displays::new(0);
    let offered = list.request(0, &control).unwrap();
    assert_eq!(offered.active, 1);
    let (done, finished) = std::sync::mpsc::channel();
    let limit = control.clone();
    let watchdog = std::thread::spawn(move || {
        if finished.recv_timeout(Duration::from_secs(45)).is_err() {
            limit.stop();
        }
    });
    let mut seen = Vec::new();
    let result = run(VideoSettings { fps: 60, display: 0, constant_rate: false }, control.clone(), |e| match e {
        VideoEvent::DisplayChanged { index, capture_us } => {
            assert!(capture_us > 0);
            let reply = list.opened(index, capture_us);
            assert_eq!(reply.active, reply.requested);
        }
        VideoEvent::Frame(_) if !list.switching() => {
            assert_eq!(control.display_rect(), screens[list.active]);
            seen.push(list.active);
            match seen.len() {
                1 => assert!(list.request(2, &control).is_none()),
                2 => assert!(list.request(1, &control).is_none()),
                _ => control.stop(),
            }
        }
        _ => {}
    });
    let _ = done.send(());
    watchdog.join().unwrap();
    result.unwrap();
    assert_eq!(seen, [0, 1, 0]);
}
