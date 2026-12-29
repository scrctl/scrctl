//! Exercise the same blocking API as Kotlin and Swift against the independent
//! synthetic host in tools/sunshine-lab. The test never accepts a LAN address.
use rfb_ffi::{GsConfig, GsEvent, GsGamepad, GsHost, GsSession};
use std::{
    env,
    time::{Duration, Instant},
};

fn play(address: &str, identity: &[u8], app_id: u32, resume: bool) {
    let session = GsSession::open(GsConfig {
        address: address.into(),
        identity: identity.into(),
        app_id,
        resume,
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_kbps: 10_000,
        prefer_hevc: true, // The fixture is AVC-only.
        audio: true,
        view_only: false,
    })
    .unwrap();
    let (mut ready, mut paused, mut playing, mut refreshed) = (false, false, false, false);
    let (mut frames, mut blocks, mut last_pts) = (0, 0, None);
    let stress = !resume && env::var("SCRCTL_SUNSHINE_LAB_STRESS").as_deref() == Ok("1");
    let deadline = Instant::now() + Duration::from_secs(if stress { 65 } else { 20 });
    let mut last_video = Instant::now();
    let mut outage = None;
    let mut recoveries = 0;
    #[cfg(target_os = "macos")]
    let (mut decoder, mut green, mut blue) = (spice_apple_video::Decoder::new(), false, false);
    while frames < 75
        || blocks < 100
        || !refreshed
        || (stress && last_pts.unwrap_or(0) < 58_000_000)
    {
        assert!(
            Instant::now() < deadline,
            "media timeout at {frames} frames, {blocks} PCM blocks"
        );
        match session.next_event(100) {
            GsEvent::Ready {
                width,
                height,
                hevc,
            } => {
                assert!(!ready);
                assert_eq!((width, height, hevc), (1280, 720, false));
                ready = true;
            }
            GsEvent::InputPaused { paused: value } => {
                assert!(ready);
                if stress && value && playing && last_video.elapsed() >= Duration::from_secs(1) {
                    outage = Some((frames, blocks));
                }
                if !value {
                    assert!(paused && frames > 0);
                    if let Some((before, audio)) = outage.take() {
                        assert!(frames > before, "input resumed before a recovery frame");
                        assert!(blocks > audio, "audio stopped during video outage");
                        recoveries += 1;
                    }
                    if playing {
                        refreshed = true;
                    }
                    playing = true;
                }
                paused = value;
            }
            GsEvent::Video {
                data,
                pts_us,
                keyframe,
            } => {
                assert!(ready && keyframe);
                assert!(data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1]));
                assert!(last_pts.is_none_or(|previous| previous < pts_us));
                last_pts = Some(pts_us);
                last_video = Instant::now();
                frames += 1;
                #[cfg(target_os = "macos")]
                {
                    // Check changes in decoded pixels, not just byte counts. An
                    // initial decode may take time, so sample once every few frames.
                    if frames % 5 == 0 {
                        let bgra = decoder.decode(&data, 1280, 720).unwrap().unwrap();
                        assert_eq!(bgra.len(), 1280 * 720 * 4);
                        let center = (360 * 1280 + 640) * 4;
                        assert!(bgra[center..center + 3].iter().all(|&v| v > 220));
                        green |= bgra[1] > 80 && bgra[0] < 50;
                        blue |= bgra[0] > 80 && bgra[1] < 50;
                    }
                }
                if frames == 18 {
                    assert!(playing && !paused);
                    session.mouse_absolute(100, 200, 1280, 720);
                    session.mouse_relative(-1, 2);
                    session.mouse_button(1, true);
                    session.mouse_button(1, false);
                    session.key(65, true, 0);
                    session.key(65, false, 0);
                    session.scroll(120, -120);
                    session.text("Scrctl".into());
                    session.gamepad(GsGamepad {
                        connected: true,
                        index: 2,
                        buttons: 0x1000,
                        left_x: -1432,
                        right_trigger: 120,
                        ..Default::default()
                    });
                }
                if frames == 25 {
                    session.set_view_only(true);
                    session.release_input();
                    session.request_idr();
                }
                if frames == 40 {
                    session.set_view_only(false);
                    session.gamepad(GsGamepad {
                        index: 2,
                        ..Default::default()
                    });
                }
            }
            GsEvent::Audio { pcm } => {
                assert_eq!(pcm.len(), 960);
                assert!(pcm.iter().all(|&sample| sample == 0));
                blocks += 1;
            }
            GsEvent::Closed { reason } => panic!("unexpected close: {reason}"),
            GsEvent::Idle => {}
        }
    }
    assert!(!paused);
    if stress {
        assert_eq!(recoveries, 3, "missing automatic video pause/recovery");
        assert!(
            frames >= 3000 && blocks >= 11_400,
            "only {frames} frames and {blocks} audio blocks"
        );
    }
    #[cfg(target_os = "macos")]
    assert!(green && blue, "no transition in the decoded test chart");
    eprintln!(
        "resume={resume} received {frames} frames, {blocks} PCM blocks; input pause/recovery passed"
    );
    session.disconnect();
    assert!(matches!(session.next_event(500),GsEvent::Closed{reason} if reason.is_empty()));
}

#[test]
#[ignore = "requires the loopback-only synthetic host in tools/sunshine-lab"]
fn pair_launch_release_and_resume() {
    let port = env::var("SCRCTL_SUNSHINE_LAB_PORT")
        .expect("provide the local Sunshine lab port")
        .parse::<u16>()
        .unwrap();
    assert!((1024..=65514).contains(&port));
    let address = format!("127.0.0.1:{port}");
    let host = GsHost::new(address.clone()).unwrap();
    let identity = host.pair("1234".into()).unwrap();
    let catalog = host.catalog(identity.clone()).unwrap();
    assert_eq!(catalog.current_game, 0);
    assert!(!catalog.hevc);
    assert!(!catalog.fingerprint.is_empty());
    let app = catalog
        .apps
        .iter()
        .find(|app| app.title == "Test Pattern")
        .unwrap();
    play(&address, &identity, app.id, false);
    // Local close returns immediately. Give ENet time to acknowledge the
    // shutdown and the independent host time to observe it before resuming.
    std::thread::sleep(Duration::from_millis(200));
    let host = GsHost::new(address.clone()).unwrap();
    let after_close = host.catalog(identity.clone()).unwrap();
    assert_eq!(after_close.current_game, app.id);
    assert_eq!(after_close.fingerprint, catalog.fingerprint);
    assert_eq!(after_close.host_id, catalog.host_id);
    play(&address, &identity, app.id, true);
}
