use super::*;
use crate::video::EncodedFrame;

fn monitors() -> Vec<Screen> {
    vec![
        DisplayRect { left: 0, top: 0, width: 1920, height: 1080 }.into(),
        DisplayRect { left: -1280, top: 30, width: 1280, height: 1024 }.into(),
    ]
}

/// A request as the session reads it off the wire: zero asks for the list only.
fn want(number: u32) -> Wanted {
    if number == 0 { Wanted::List } else { Wanted::One(number) }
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
    let first = list.select(want(0), monitors(), &c).unwrap();
    assert_eq!((first.active, first.displays[1].width), (1, 1280));
    for invalid in [1, 3, u32::MAX] {
        assert_eq!(list.select(want(invalid), monitors(), &c).unwrap().active, 1);
    }
    let mut changed = monitors();
    changed[1] = DisplayRect { width: 800, ..changed[1].rect }.into();
    assert_eq!(list.select(want(2), changed.clone(), &c).unwrap().active, 1);
    assert!(!c.stopped());
    assert!(list.select(want(2), changed, &c).is_none());
    assert!(list.switching() && c.stopped());
    assert_eq!(c.next_display.load(Ordering::Relaxed), 2);
}

#[test]
fn a_switch_keeps_the_session_and_reports_only_the_new_keyframe() {
    let c = VideoControl::new(Default::default());
    let mut order = Vec::new();
    let mut output = Vec::new();
    drive(
        VideoSettings { fps: 120, display: 0, all: false, constant_rate: false },
        c.clone(),
        |e| output.push(e),
        |s, control, emit| {
            assert!(Arc::ptr_eq(&c, &control));
            assert_eq!(s.fps, 120);
            order.push(s.display);
            assert_eq!(control.display_rect(), DisplayRect::default());
            control.set_display_rect(monitors()[s.display].rect);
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
            VideoEvent::DisplayChanged { index: 1, all: false, capture_us: 4 },
            VideoEvent::Frame(_),
            VideoEvent::DisplayChanged { index: 0, all: false, capture_us: 5 },
            VideoEvent::Frame(_),
        ]
    ));
}

#[test]
fn failed_open_restores_the_previous_capture_once() {
    let mut order = Vec::new();
    let mut changed = None;
    drive(
        VideoSettings { fps: 60, display: 0, all: false, constant_rate: false },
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
        VideoSettings { fps: 60, display: 0, all: false, constant_rate: false },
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

/// The tests that capture the real displays run one at a time: two captures of one display in
/// one process get in each other's way.
#[cfg(windows)]
static REAL_DISPLAYS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(windows)]
#[test]
#[ignore = "captures two real Windows displays without saving pictures or sending input"]
fn windows_switch_monitors_during_capture() {
    let _alone = REAL_DISPLAYS.lock().unwrap_or_else(|held| held.into_inner());
    let screens = layout();
    assert!(screens.len() >= 2, "requires two active Windows displays");
    let control = VideoControl::new(Arc::new(std::sync::atomic::AtomicU64::new(5_400_000)));
    let mut list = Displays::new(0);
    let offered = list.request(0, false, &control).unwrap();
    assert_eq!(offered.active, 1);
    let (done, finished) = std::sync::mpsc::channel();
    let limit = control.clone();
    let watchdog = std::thread::spawn(move || {
        if finished.recv_timeout(Duration::from_secs(45)).is_err() {
            limit.stop();
        }
    });
    let mut seen = Vec::new();
    let result = run(VideoSettings { fps: 60, display: 0, all: false, constant_rate: false }, control.clone(), |e| match e {
        VideoEvent::DisplayChanged { index, all, capture_us } => {
            assert!(capture_us > 0 && !all);
            let reply = list.opened(index, all, capture_us);
            assert_eq!(reply.active, reply.requested);
        }
        VideoEvent::Frame(_) if !list.switching() => {
            assert_eq!(control.display_rect(), screens[list.active].rect);
            seen.push(list.active);
            match seen.len() {
                1 => assert!(list.request(2, false, &control).is_none()),
                2 => assert!(list.request(1, false, &control).is_none()),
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

#[cfg(windows)]
#[test]
#[ignore = "captures every real Windows display in one picture without saving pictures or sending input"]
fn windows_shows_every_display_during_capture() {
    let _alone = REAL_DISPLAYS.lock().unwrap_or_else(|held| held.into_inner());
    let screens = layout();
    assert!(screens.len() >= 2 && crate::video::shows_all(), "requires two active Windows displays on one adapter");
    // The part of the desktop the picture is of does not depend on how far it is scaled down.
    let desk = mosaic(&screens, u32::MAX, u64::MAX).unwrap().rect;
    let control = VideoControl::new(Arc::new(std::sync::atomic::AtomicU64::new(5_400_000)));
    let mut list = Displays::new(0);
    let offered = list.request(0, false, &control).unwrap();
    assert!(offered.all_offered && !offered.all);
    let (done, finished) = std::sync::mpsc::channel();
    let limit = control.clone();
    let watchdog = std::thread::spawn(move || {
        if finished.recv_timeout(Duration::from_secs(45)).is_err() {
            limit.stop();
        }
    });
    let mut size = (0, 0);
    let mut seen = Vec::new();
    let result = run(VideoSettings { fps: 60, display: 0, all: false, constant_rate: false }, control.clone(), |e| match e {
        VideoEvent::Config { width, height, .. } => size = (width, height),
        VideoEvent::DisplayChanged { index, all, capture_us } => {
            assert!(capture_us > 0);
            let reply = list.opened(index, all, capture_us);
            // The number stays with the display shown before.
            assert_eq!((reply.active, reply.all, reply.all_requested), (1, all, all));
        }
        VideoEvent::Frame(_) if !list.switching() => {
            // Input lands where the picture shows it: on the whole desk, or on the one display.
            assert_eq!(control.display_rect(), if list.all { desk } else { screens[0].rect });
            seen.push((list.all, size));
            match seen.len() {
                1 => assert!(list.request(0, true, &control).is_none()),
                2 => assert!(list.request(1, false, &control).is_none()),
                _ => control.stop(),
            }
        }
        _ => {}
    });
    let _ = done.send(());
    watchdog.join().unwrap();
    result.unwrap();
    let one = (screens[0].pixels.0 & !1, screens[0].pixels.1 & !1);
    assert_eq!(seen.iter().map(|(all, _)| *all).collect::<Vec<_>>(), [false, true, false]);
    assert_eq!((seen[0].1, seen[2].1), (one, one));
    // As wide for its height as the desk is, to within the even pixels it is rounded to.
    let (width, height) = seen[1].1;
    assert!(width.max(height) <= 4096, "{width}x{height}");
    assert!((width as i64 * desk.height as i64 - height as i64 * desk.width as i64).abs() <= 2 * desk.width.max(desk.height) as i64);
}

#[test]
fn a_display_is_listed_by_its_pixels_and_placed_by_its_desktop_units() {
    // A Retina display beside a plain one, as macOS describes them: the desktop in points,
    // the pictures in pixels.
    let retina = Screen { rect: DisplayRect { left: 0, top: 0, width: 1512, height: 982 }, pixels: (3024, 1964) };
    let plain: Screen = DisplayRect { left: 1512, top: 0, width: 1920, height: 1080 }.into();
    assert_eq!(plain.pixels, (1920, 1080));
    let c = VideoControl::new(Default::default());
    let mut list = Displays::new(0);
    let state = list.select(want(0), vec![retina, plain], &c).unwrap();
    assert_eq!((state.displays[0].width, state.displays[0].height), (3024, 1964));
    assert_eq!((state.displays[1].width, state.displays[1].height), (1920, 1080));
    assert_eq!(state.active, 1);
    // Where each stands, for the viewer to show them in that order: in the desktop's units.
    assert_eq!((state.displays[0].x, state.displays[0].y), (0, 0));
    assert_eq!((state.displays[1].x, state.displays[1].y), (1512, 0));
    let left: Screen = DisplayRect { left: -2560, top: -200, width: 2560, height: 1440 }.into();
    let state = Displays::new(0).select(want(0), vec![plain, left], &c).unwrap();
    assert_eq!((state.displays[1].x, state.displays[1].y), (-2560, -200));
}

#[test]
fn the_number_follows_a_display_the_capture_followed_when_the_order_changed() {
    let c = VideoControl::new(Default::default());
    let mut list = Displays::new(1);
    // Showing the second display, which is where the capture says it is.
    c.set_display_rect(monitors()[1].rect);
    assert_eq!(list.select(want(0), monitors(), &c).unwrap().active, 2);
    // The system makes it the first. The capture stays on it; so does the number.
    let mut swapped = monitors();
    swapped.reverse();
    let state = list.select(want(0), swapped.clone(), &c).unwrap();
    assert_eq!((state.active, state.displays[0].width), (1, 1280));
    // What is now the second can be asked for, and what is shown cannot be asked for again.
    assert_eq!(list.select(want(1), swapped.clone(), &c).unwrap().active, 1);
    assert!(!c.stopped());
    assert!(list.select(want(2), swapped, &c).is_none());
    assert_eq!(c.next_display.load(Ordering::Relaxed), 2);
}

#[test]
fn a_capture_ended_at_this_machine_is_not_reopened_on_another_display() {
    // On the second display, and the person at the machine stops the sharing.
    let mut order = Vec::new();
    let result = drive(
        VideoSettings { fps: 60, display: 0, all: false, constant_rate: false },
        VideoControl::new(Default::default()),
        |_| {},
        |s, c, emit| {
            order.push(s.display);
            match order.len() {
                1 => c.next_display.store(2, Ordering::Release),
                2 => {
                    emit(frame(true, 9));
                    return Err(crate::video::Final("stopped at this machine".into()).into());
                }
                _ => panic!("sharing was started again after it was stopped"),
            }
            Ok(())
        },
    );
    assert_eq!(order, [0, 1]);
    assert!(result.unwrap_err().downcast_ref::<crate::video::Final>().is_some());

    // The same while the new display was still being opened: the one before is not resumed.
    let mut order = Vec::new();
    let result = drive(
        VideoSettings { fps: 60, display: 0, all: false, constant_rate: false },
        VideoControl::new(Default::default()),
        |_| {},
        |s, c, _| {
            order.push(s.display);
            match order.len() {
                1 => c.next_display.store(2, Ordering::Release),
                2 => return Err(crate::video::Final("stopped at this machine".into()).into()),
                _ => panic!("sharing was started again after it was stopped"),
            }
            Ok(())
        },
    );
    assert_eq!(order, [0, 1]);
    assert!(result.is_err());
}

#[test]
fn every_display_is_asked_for_once_and_left_by_naming_one() {
    if !crate::video::shows_all() {
        // A platform whose capture cannot do it neither offers it nor starts it.
        let c = VideoControl::new(Default::default());
        let mut list = Displays::new(0);
        list.select(Wanted::List, monitors(), &c).unwrap();
        let state = list.request(0, true, &c).unwrap();
        assert!(state.all_requested && !state.all && !state.all_offered);
        assert!(!c.stopped());
        return;
    }
    let c = VideoControl::new(Default::default());
    let mut list = Displays::new(0);
    let first = list.select(Wanted::List, monitors(), &c).unwrap();
    assert!(first.all_offered && !first.all && !first.all_requested);
    // One display is nothing to lay out.
    let mut alone = Displays::new(0);
    let state = alone.select(Wanted::List, monitors()[..1].to_vec(), &c).unwrap();
    assert!(!state.all_offered);
    let state = alone.select(Wanted::All, monitors()[..1].to_vec(), &c).unwrap();
    assert!(state.all_requested && !state.all);
    assert!(!c.stopped());

    assert!(list.select(Wanted::All, monitors(), &c).is_none());
    assert!(list.switching() && c.stopped());
    assert_eq!(c.next_display.swap(0, Ordering::Relaxed), ALL_DISPLAYS);
    // The capture covers the whole desktop now, which is no one display's place.
    c.set_display_rect(DisplayRect { left: -1280, top: 0, width: 3200, height: 1080 });
    let state = list.shown(0, true, 77, monitors());
    assert!(state.all && state.all_requested && state.all_offered);
    assert_eq!((state.active, state.requested, state.first_capture_us), (1, 0, 77));
    // Asked again, nothing is opened.
    let again = list.request(0, true, &c).unwrap();
    assert!(again.all && again.all_requested);
    assert!(!c.stopped());
    // The display shown before can be asked for: it is not what is shown now.
    assert!(list.select(Wanted::One(1), monitors(), &c).is_none());
    assert_eq!(c.next_display.swap(0, Ordering::Relaxed), 1);
    let state = list.shown(0, false, 78, monitors());
    assert!(!state.all && !state.all_requested);
    assert_eq!((state.active, state.requested), (1, 1));
}

#[test]
fn every_display_opens_beside_the_one_shown_and_falls_back_to_it() {
    // From the second display to all of them, and back to the second when that fails later.
    let mut order = Vec::new();
    let mut changes = Vec::new();
    drive(
        VideoSettings { fps: 60, display: 0, all: false, constant_rate: false },
        VideoControl::new(Default::default()),
        |e| {
            if let VideoEvent::DisplayChanged { index, all, .. } = e {
                changes.push((index, all));
            }
        },
        |s, c, emit| {
            order.push((s.display, s.all));
            match order.len() {
                1 => c.next_display.store(2, Ordering::Release),
                2 => {
                    emit(frame(true, 1));
                    c.next_display.store(ALL_DISPLAYS, Ordering::Release);
                }
                3 => {
                    emit(frame(true, 2));
                    anyhow::bail!("the encoder does not take a picture this wide");
                }
                4 => {
                    emit(frame(true, 3));
                    c.stop();
                }
                _ => panic!("reopening forever"),
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(order, [(0, false), (1, false), (1, true), (1, false)]);
    assert_eq!(changes, [(1, false), (1, true), (1, false)]);

    // Every display never gives a picture: what was shown is resumed, as with one display.
    let mut order = Vec::new();
    drive(
        VideoSettings { fps: 60, display: 0, all: false, constant_rate: false },
        VideoControl::new(Default::default()),
        |_| {},
        |s, c, emit| {
            order.push((s.display, s.all));
            match order.len() {
                1 => c.next_display.store(ALL_DISPLAYS, Ordering::Release),
                2 => anyhow::bail!("no picture"),
                3 => {
                    emit(frame(true, 4));
                    c.stop();
                }
                _ => panic!("reopening forever"),
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(order, [(0, false), (0, true), (0, false)]);
}

#[test]
fn displays_are_laid_out_in_one_picture_as_they_stand() {
    let tile = |x, y, width, height| Tile { x, y, width, height };
    // Three of the same size in a row, in pixels: 5760 across, scaled to the longest picture.
    let row: Vec<Screen> = [-1920, 0, 1920]
        .into_iter()
        .map(|left| DisplayRect { left, top: 0, width: 1920, height: 1080 }.into())
        .collect();
    let all = mosaic(&row, 3840, 3840 * 2160).unwrap();
    assert_eq!(all.rect, DisplayRect { left: -1920, top: 0, width: 5760, height: 1080 });
    assert_eq!((all.width, all.height), (3840, 720));
    assert_eq!(all.tiles, [tile(0, 0, 1280, 720), tile(1280, 0, 1280, 720), tile(2560, 0, 1280, 720)]);

    // Small enough to be shown as they are, the second standing lower and to the left.
    let all = mosaic(&monitors(), 3840, 3840 * 2160).unwrap();
    assert_eq!(all.rect, DisplayRect { left: -1280, top: 0, width: 3200, height: 1080 });
    assert_eq!((all.width, all.height), (3200, 1080));
    assert_eq!(all.tiles, [tile(1280, 0, 1920, 1080), tile(0, 30, 1280, 1024)]);

    // A Retina display beside a plain one: the desktop in points, and no more pixels to a
    // point than the limit leaves, the same for both.
    let retina = Screen { rect: DisplayRect { left: 0, top: 0, width: 1512, height: 982 }, pixels: (3024, 1964) };
    let plain: Screen = DisplayRect { left: 1512, top: 0, width: 1920, height: 1080 }.into();
    let all = mosaic(&[retina, plain], 3840, 3840 * 2160).unwrap();
    assert_eq!(all.rect, DisplayRect { left: 0, top: 0, width: 3432, height: 1080 });
    assert_eq!((all.width, all.height), (3840, 1208));
    assert_eq!(all.tiles[0], tile(0, 0, 1690, 1098));
    assert_eq!(all.tiles[1], tile(1690, 0, 2150, 1208));
    // Alone, a Retina display keeps its pixels.
    let alone = mosaic(&[retina], 3840, 3840 * 2160).unwrap();
    assert_eq!((alone.width, alone.height, alone.tiles[0]), (3024, 1964, tile(0, 0, 3024, 1964)));

    // Four in a square are within the longest side and over the pixels: scaled by the pixels.
    let square: Vec<Screen> = [(0, 0), (2560, 0), (0, 1440), (2560, 1440)]
        .into_iter()
        .map(|(left, top)| DisplayRect { left, top, width: 2560, height: 1440 }.into())
        .collect();
    let all = mosaic(&square, 4096, 3840 * 2160).unwrap();
    assert!(all.width as u64 * all.height as u64 <= 3840 * 2160);
    assert_eq!((all.width, all.height), (3840, 2160));
    for (tile, screen) in all.tiles.iter().zip(&square) {
        assert_eq!((tile.width, tile.height), (1920, 1080));
        assert_eq!((tile.x, tile.y), (screen.rect.left as u32 * 3 / 4, screen.rect.top as u32 * 3 / 4));
    }

    // Every edge is even, whatever the sizes, and no tile leaves the picture.
    let odd: Vec<Screen> = vec![
        DisplayRect { left: 0, top: 0, width: 1366, height: 768 }.into(),
        DisplayRect { left: 1366, top: -131, width: 1681, height: 1051 }.into(),
        DisplayRect { left: -1025, top: 77, width: 1025, height: 769 }.into(),
    ];
    for limit in [640, 1921, 3840] {
        let all = mosaic(&odd, limit, 3840 * 2160).unwrap();
        assert!(all.width.max(all.height) <= limit && all.width % 2 == 0 && all.height % 2 == 0);
        for tile in &all.tiles {
            assert!(tile.x % 2 == 0 && tile.y % 2 == 0 && tile.width % 2 == 0 && tile.height % 2 == 0);
            assert!(tile.x + tile.width <= all.width && tile.y + tile.height <= all.height);
        }
    }
    assert!(mosaic(&[], 3840, 3840 * 2160).is_none());
    assert!(mosaic(&[DisplayRect::default().into()], 3840, 3840 * 2160).is_none());
}
