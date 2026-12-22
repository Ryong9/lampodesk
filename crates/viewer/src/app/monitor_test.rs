use super::*;

#[test]
#[ignore = "opens a real DX12 viewer window on each Windows monitor"]
fn windows_monitor_transition() {
    use winit::platform::{pump_events::EventLoopExtPumpEvents, windows::EventLoopBuilderExtWindows};
    let mut events = EventLoop::<UiEvent>::with_user_event()
        .with_any_thread(true)
        .build()
        .unwrap();
    let options = Options {
        title: "lampodesk | Monitor test".into(),
        input: None,
        view_only: true,
        snapshot: None,
        test_send_file: None,
        test_pick: false,
        test_pointer: None,
        test_displays: Vec::new(),
        exit_after: None,
        test_minimize_after: None,
        prefs_path: None,
    };
    let mut app = new_app(&events, options, Shared::new());
    let pump = |events: &mut EventLoop<UiEvent>, app: &mut App| {
        for _ in 0..10 {
            events.pump_app_events(Some(Duration::from_millis(12)), app);
        }
    };
    pump(&mut events, &mut app);
    let window = app.window.clone().expect("viewer window");
    let mut monitors: Vec<_> = window.available_monitors().collect();
    monitors.sort_by_key(|m| m.position().x);
    assert!(monitors.len() >= 2);
    let size = PhysicalSize::new(960, 600);
    let _ = window.request_inner_size(size);
    pump(&mut events, &mut app);
    let frame = Frame {
        width: 640,
        height: 360,
        y: vec![170; 640 * 360],
        uv: vec![128; 640 * 180],
        timestamp_us: 1,
    };
    let renderer = app.renderer.as_mut().expect("DX12 renderer");
    assert!(matches!(renderer.render_latest(|| Some(frame), None), Ok(Some(_))));
    for monitor in monitors.iter().chain(monitors.iter().rev()) {
        let p = monitor.position();
        let started = Instant::now();
        window.set_outer_position(PhysicalPosition::new(p.x + 80, p.y + 80));
        pump(&mut events, &mut app);
        println!(
            "monitor pos={p:?} scale={} client={:?} elapsed={:?}",
            window.scale_factor(),
            window.inner_size(),
            started.elapsed()
        );
        assert_eq!(window.current_monitor().unwrap(), *monitor);
        assert_eq!(window.inner_size(), size);
        assert!(!app.resize_pending);
        let renderer = app.renderer.as_ref().unwrap();
        assert_eq!(renderer.surface_size(), size);
        assert_eq!(renderer.picture_size(), Some((640, 360)));
        let (x, y, w, h) = renderer.picture_rect().unwrap();
        assert_eq!(
            app.to_remote(PhysicalPosition::new(x + w / 2.0, y + h / 2.0)),
            Some((0.5, 0.5))
        );
    }
    for w in [820, 940, 870, 900] {
        let _ = window.request_inner_size(PhysicalSize::new(w, 540));
    }
    pump(&mut events, &mut app);
    assert_eq!(window.inner_size(), PhysicalSize::new(900, 540));
    assert_eq!(app.renderer.as_ref().unwrap().surface_size(), window.inner_size());
    assert!(!app.resize_pending);
    assert_eq!(app.renderer.as_ref().unwrap().picture_size(), Some((640, 360)));
}
