#![cfg(target_vendor = "apple")]
use spice_apple_video::Decoder;

const RED: &[u8] = include_bytes!("data/red-32x24.h264");
const BLUE: &[u8] = include_bytes!("data/blue-64x32.h264");

fn assert_color(frame: &[u8], width: usize, height: usize, blue: bool) {
    assert_eq!(frame.len(), width * height * 4);
    let pixel = &frame[(height / 2 * width + width / 2) * 4..][..4];
    assert_eq!(pixel[3], 255);
    if blue {
        assert!(pixel[0] > 180 && pixel[2] < 60, "{pixel:?}");
    } else {
        assert!(pixel[2] > 180 && pixel[0] < 60, "{pixel:?}");
    }
}

#[test]
fn real_annex_b_decode_and_parameter_set_change() {
    let mut decoder = Decoder::new();
    assert_eq!(decoder.is_hardware_accelerated(), None);
    let frame = decoder.decode(RED, 32, 24).unwrap().expect("red frame");
    assert_color(&frame, 32, 24, false);
    let frame = decoder.decode(BLUE, 64, 32).unwrap().expect("blue frame");
    assert_color(&frame, 64, 32, true);
}

#[test]
fn rejects_wrong_dimensions_and_bad_input() {
    let mut decoder = Decoder::new();
    assert!(decoder.decode(RED, 31, 24).is_err());
    assert!(decoder.decode(&[1, 2, 3], 32, 24).is_err());
    assert!(decoder.decode(RED, 0, 24).is_err());
    let frame = decoder
        .decode(RED, 32, 24)
        .unwrap()
        .expect("decoder recovers");
    assert_color(&frame, 32, 24, false);
}

#[test]
fn decoder_can_move_between_threads() {
    let decoder = Decoder::new();
    std::thread::spawn(move || {
        let mut decoder = decoder;
        assert!(decoder.decode(RED, 32, 24).unwrap().is_some());
    })
    .join()
    .unwrap();
}

#[test]
fn decodes_sequential_i_and_p_access_units() {
    let mut decoder = Decoder::new();
    let frames: [&[u8]; 3] = [
        include_bytes!("data/ip-frame-0.h264"),
        include_bytes!("data/ip-frame-1.h264"),
        include_bytes!("data/ip-frame-2.h264"),
    ];
    let decoded: Vec<_> = frames
        .iter()
        .map(|au| decoder.decode(au, 64, 48).unwrap().expect("decoded frame"))
        .collect();
    eprintln!(
        "VideoToolbox hardware acceleration: {:?}",
        decoder.is_hardware_accelerated()
    );
    for frame in &decoded {
        assert_eq!(frame.len(), 64 * 48 * 4);
        assert!(frame.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
    }
    assert_ne!(decoded[0], decoded[1], "P frame should contain motion");
    assert_ne!(
        decoded[1], decoded[2],
        "subsequent P frame should contain motion"
    );
}
