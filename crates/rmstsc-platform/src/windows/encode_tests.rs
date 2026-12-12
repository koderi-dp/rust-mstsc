use std::time::{Duration, Instant};

use ironrdp_egfx::decode::H264Decoder as _;
use ironrdp_egfx_native::{MediaFoundationH264Decoder, YuvMatrix};

use super::*;
use crate::capture::ScreenCapture;
use crate::encode::GpuEncoder;

/// Small dark text on light ground, with a row of coloured blocks at the top: tight BGRA rows.
fn pattern(width: u32, height: u32, shift: u32) -> Vec<u8> {
    const COLOURS: [[u8; 3]; 6] = [[0, 0, 0], [255, 255, 255], [220, 30, 30], [30, 160, 60], [40, 60, 200], [240, 200, 40]];
    let mut pixels = Vec::with_capacity(usize::try_from(width * height * 4).unwrap());
    for y in 0..height {
        for x in 0..width {
            let block = usize::try_from(x / 32).unwrap();
            let [r, g, b] = if y < 32 && block < COLOURS.len() {
                COLOURS[block]
            } else {
                let x = (x + shift) % width;
                let cell = (x / 8).wrapping_mul(7919) ^ (y / 12).wrapping_mul(104_729);
                let bit = (cell.wrapping_mul(2_654_435_761) >> ((x % 8) + 8 * (y % 3))) & 1;
                if bit == 1 && x % 8 != 7 && y % 12 < 9 { [0x20, 0x20, 0x28] } else { [0xF4, 0xF4, 0xF0] }
            };
            pixels.extend_from_slice(&[b, g, r, 0xFF]);
        }
    }
    pixels
}

/// Mean and largest per-channel difference of the decoded picture (tight RGBA of `stride`
/// pixels a row) from `bgra` over `width` x `height`.
fn error(rgba: &[u8], stride: u32, bgra: &[u8], (width, height): (u32, u32)) -> (f64, u8) {
    let (mut sum, mut max) = (0u64, 0u8);
    for y in 0..height {
        for x in 0..width {
            let d = usize::try_from((y * stride + x) * 4).unwrap();
            let s = usize::try_from((y * width + x) * 4).unwrap();
            for (decoded, source) in [(0, 2), (1, 1), (2, 0)] {
                let diff = rgba[d + decoded].abs_diff(bgra[s + source]);
                sum += u64::from(diff);
                max = max.max(diff);
            }
        }
    }
    (sum as f64 / (f64::from(width) * f64::from(height) * 3.0), max)
}

fn decoder() -> MediaFoundationH264Decoder {
    MediaFoundationH264Decoder::new(YuvMatrix::Bt709Full).unwrap()
}

/// The client's picture: decoded with Windows' decoder and BT.709 full range.
fn decode(decoder: &mut MediaFoundationH264Decoder, data: &[u8]) -> (Vec<u8>, u32) {
    let frame = decoder.decode(data).unwrap();
    (frame.data().to_vec(), frame.width())
}

fn texture_with(device: &ID3D11Device, width: u32, height: u32, pixels: &[u8]) -> ID3D11Texture2D {
    let texture = bgra_texture(device, width, height).unwrap();
    // SAFETY: valid device.
    let context = unsafe { device.GetImmediateContext() }.unwrap();
    // SAFETY: valid context and texture; `pixels` holds `height` rows of `width * 4` bytes.
    unsafe { context.UpdateSubresource(&texture, 0, None, pixels.as_ptr().cast(), width * 4, 0) };
    texture
}

/// The GPU's encoder, or `None` with the reason printed where there is none.
fn hardware_or_skip(open: impl FnOnce() -> Result<GpuEncoder, EncodeError>) -> Option<GpuEncoder> {
    match open() {
        Ok(encoder) => Some(encoder),
        Err(error @ (EncodeError::Unavailable(_) | EncodeError::NoVideoDevice(_))) => {
            eprintln!("SKIPPED: no hardware H.264 encoder here: {error}");
            None
        }
        Err(error) => panic!("{error}"),
    }
}

/// Direct3D's software rasterizer (WARP) without video support: the kind of device a machine
/// without a GPU has (GitHub's hosted runners, where the capture's device is one).
fn software_device() -> ID3D11Device {
    let mut device = None;
    // SAFETY: no adapter, so any driver type is allowed; the out pointer is a valid local.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }
    .unwrap();
    device.unwrap()
}

/// On a device that cannot process video, every kind of encoder is refused with its own kind of
/// error, the one the tests of a captured screen skip on (and the server falls back to OpenH264
/// on, as on any error).
#[test]
fn a_device_without_video_is_refused_with_its_own_error() {
    let gpu = GpuDevice::from_device(software_device());
    for choice in [EncoderChoice::Auto, EncoderChoice::HardwareOnly, EncoderChoice::SoftwareOnly] {
        match GpuEncoder::for_capture(&gpu, 640, 360, choice) {
            Err(EncodeError::NoVideoDevice(why)) => println!("{choice:?}: {why}"),
            other => panic!("{choice:?}: expected NoVideoDevice, got {other:?}"),
        }
    }
}

#[test]
fn pictures_from_memory_come_back_from_the_clients_decoder() {
    let (width, height) = (640, 360);
    let Some(mut encoder) = hardware_or_skip(|| GpuEncoder::for_memory(width, height, EncoderChoice::HardwareOnly)) else {
        return;
    };
    let info = encoder.info().clone();
    println!("{info}: {info:?}");
    assert!(info.hardware && !info.gpu_input);
    let mut decoder = decoder();
    let pixels = pattern(width, height, 0);
    assert!(encoder.update(Rect::new(0, 0, width, height), &pixels));
    assert!(!encoder.update(Rect::new(600, 0, 64, 4), &[0; 64 * 4 * 4]), "past the picture's edge");
    let first = encoder.encode(None, true, 16).unwrap();
    assert!(first.key);
    let (rgba, stride) = decode(&mut decoder, &first.data);
    let (mean, _) = error(&rgba, stride, &pixels, (width, height));
    println!("key frame: {} bytes, mean error {mean:.2}", first.data.len());
    // Dense 1-pixel text in every channel: about 2.2 at QP 16 on the Qualcomm encoder; a wrong
    // colour conversion or a picture of the wrong place is 10 and more.
    assert!(mean <= 4.0, "mean error {mean:.2}");

    // A changed area: an ordinary frame, and the picture follows.
    let changed = pattern(width, height, 40);
    let area = Rect::new(64, 100, 200, 48);
    let rows: Vec<u8> = (area.y..area.bottom())
        .flat_map(|y| {
            let at = usize::try_from((y * width + area.x) * 4).unwrap();
            changed[at..at + usize::try_from(area.width * 4).unwrap()].to_vec()
        })
        .collect();
    assert!(encoder.update(area, &rows));
    let next = encoder.encode(None, false, 16).unwrap();
    assert!(!next.key);
    let mut expected = pixels.clone();
    for y in area.y..area.bottom() {
        let at = usize::try_from((y * width + area.x) * 4).unwrap();
        let len = usize::try_from(area.width * 4).unwrap();
        expected[at..at + len].copy_from_slice(&changed[at..at + len]);
    }
    let (rgba, stride) = decode(&mut decoder, &next.data);
    let (mean, _) = error(&rgba, stride, &expected, (width, height));
    println!("changed area: {} bytes, mean error {mean:.2}", next.data.len());
    assert!(mean <= 4.0, "mean error {mean:.2}");
}

/// A texture on the caller's device goes to the encoder as it is: the path of a captured frame.
#[test]
fn a_gpu_frame_is_encoded_where_it_is() {
    let Ok(device) = video_device(D3D_DRIVER_TYPE_HARDWARE) else {
        eprintln!("SKIPPED: no hardware Direct3D 11 device");
        return;
    };
    let (width, height) = (1366, 768);
    let gpu = GpuDevice::from_device(device.clone());
    let Some(mut encoder) = hardware_or_skip(|| GpuEncoder::for_capture(&gpu, width, height, EncoderChoice::HardwareOnly)) else {
        return;
    };
    assert!(encoder.info().gpu_input);
    assert!(!encoder.update(Rect::new(0, 0, 2, 2), &[0; 16]), "a capture's encoder takes no memory");
    assert!(encoder.encode(None, false, 20).is_err(), "nothing to encode without a picture");
    let mut decoder = decoder();
    for (index, shift) in [0u32, 24, 48].into_iter().enumerate() {
        let pixels = pattern(width, height, shift);
        let texture = texture_with(&device, width, height, &pixels);
        let frame = encoder.encode(Some(GpuFrame::from_texture(&texture)), false, 18).unwrap();
        assert_eq!(frame.key, index == 0, "frame {index}");
        let (rgba, stride) = decode(&mut decoder, &frame.data);
        let (mean, _) = error(&rgba, stride, &pixels, (width, height));
        println!("frame {index}: {} bytes, convert {:?}, encode {:?}, mean error {mean:.2}", frame.data.len(), frame.convert, frame.encode);
        assert!(mean <= 4.0, "frame {index}: mean error {mean:.2}");
    }
}

/// The real screen, from the capture's own copy on the GPU, decodes to what the capture copies
/// to memory. Skipped where the screen cannot be captured (SSH, the lock screen), and where the
/// capture's device cannot process video (a machine without a GPU, where the capture runs on
/// Direct3D's software rasterizer: [`a_device_without_video_is_refused_with_its_own_error`]).
#[test]
fn the_captured_screen_is_encoded_from_the_gpu() {
    let _serial = crate::windows::capture::tests::serial();
    let Some(mut capture) = crate::windows::capture::tests::open_or_skip() else { return };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !capture.has_image() {
        assert!(Instant::now() < deadline, "no picture within 10 s");
        let _ = capture.next_frame(Duration::from_millis(200)).unwrap();
    }
    let output = capture.output().clone();
    let (width, height) = (output.width & !1, output.height & !1);
    let device = capture.gpu_device().expect("the capture's device");
    let mut encoder = match GpuEncoder::for_capture(&device, width, height, EncoderChoice::Auto) {
        Ok(encoder) => encoder,
        Err(error @ EncodeError::NoVideoDevice(_)) => {
            eprintln!("SKIPPED: the capture's device cannot process video here: {error}");
            return;
        }
        Err(error) => panic!("no encoder for the capture: {error}"),
    };
    println!("{}: {:?}", encoder.info(), encoder.info());
    let frame = encoder.encode(capture.latest_gpu(), true, 14).unwrap();
    let whole = capture.copy_to_memory(&[Rect::new(0, 0, width, height)]).unwrap().remove(0);
    let (rgba, stride) = decode(&mut decoder(), &frame.data);
    let (mean, _) = error(&rgba, stride, &whole, (width, height));
    println!("{width}x{height}: {} bytes, convert {:?}, encode {:?}, mean error {mean:.2}", frame.data.len(), frame.convert, frame.encode);
    // The screen may change between the capture's copy and the encoder's conversion; a screen
    // like a desktop changes little within that time.
    assert!(mean <= 3.0, "mean error {mean:.2}");
}

/// Encode time, frame sizes and the cost of AVC420 in coloured text, for the plan's numbers.
/// Content: this machine's screen where it can be captured, synthetic text otherwise. Run with
/// `cargo test --release -p rmstsc-platform --lib gpu_encode_speed -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, not a check; run by hand in a release build"]
fn gpu_encode_speed() {
    let screen = {
        let _serial = crate::windows::capture::tests::serial();
        ScreenCapture::open().ok().and_then(|mut capture| {
            let output = capture.output().clone();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !capture.has_image() && Instant::now() < deadline {
                let _ = capture.next_frame(Duration::from_millis(200));
            }
            let whole = Rect::new(0, 0, output.width, output.height);
            capture.copy_to_memory(&[whole]).ok().map(|mut v| (output.width, output.height, v.remove(0)))
        })
    };
    match &screen {
        Some((w, h, _)) => println!("content: this machine's screen ({w}x{h}), repeated to size"),
        None => println!("content: synthetic text (no screen to capture here)"),
    }
    let Ok(device) = video_device(D3D_DRIVER_TYPE_HARDWARE) else {
        println!("no hardware Direct3D 11 device");
        return;
    };
    let gpu = GpuDevice::from_device(device.clone());
    let content = |width: u32, height: u32, shift: u32| -> Vec<u8> {
        match &screen {
            Some((sw, sh, data)) => {
                let mut out = Vec::with_capacity(usize::try_from(width * height * 4).unwrap());
                for y in 0..height {
                    for x in 0..width {
                        let at = usize::try_from((((y + shift) % sh) * sw + (x % sw)) * 4).unwrap();
                        out.extend_from_slice(&data[at..at + 4]);
                    }
                }
                out
            }
            None => pattern(width, height, shift),
        }
    };
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    for choice in [EncoderChoice::HardwareOnly, EncoderChoice::SoftwareOnly] {
        for (width, height) in [(2560u32, 1600u32), (1920, 1080)] {
            let started = Instant::now();
            let mut encoder = match GpuEncoder::for_capture(&gpu, width, height, choice) {
                Ok(encoder) => encoder,
                Err(error) => {
                    println!("{choice:?} {width}x{height}: {error}");
                    continue;
                }
            };
            println!("{choice:?} {width}x{height}: {} set up in {:.0} ms; {:?}", encoder.info(), ms(started.elapsed()), encoder.info());
            // Scrolling: 30 pictures moving by 24 rows each, cycled.
            let frames: Vec<ID3D11Texture2D> =
                (0..30u32).map(|i| texture_with(&device, width, height, &content(width, height, i * 24))).collect();
            let mut decoder = decoder();
            let key = encoder.encode(Some(GpuFrame::from_texture(&frames[0])), true, 16).unwrap();
            decoder.decode(&key.data).unwrap();
            println!("  sharp key frame: {:.1} + {:.1} ms, {} bytes", ms(key.convert), ms(key.encode), key.data.len());
            let mut times = Vec::new();
            let mut sizes = Vec::new();
            let run = Instant::now();
            for i in 1..121usize {
                let frame = encoder.encode(Some(GpuFrame::from_texture(&frames[i % frames.len()])), false, 30).unwrap();
                times.push(frame.convert + frame.encode);
                sizes.push(frame.data.len());
                assert!(!frame.key);
            }
            let fps = 120.0 / run.elapsed().as_secs_f64();
            times.sort();
            sizes.sort_unstable();
            println!(
                "  scrolling at QP 30, 120 frames: median {:.1} ms, 95th {:.1} ms, max {:.1} ms; bytes median {} max {}; {fps:.0} frames/s back to back",
                ms(times[times.len() / 2]),
                ms(times[times.len() * 95 / 100]),
                ms(*times.last().unwrap()),
                sizes[sizes.len() / 2],
                sizes.last().unwrap()
            );
            // It stops: the sharp pass as an ordinary frame at QP 16, then nothing changes.
            let last = &frames[120 % frames.len()];
            let sharp = encoder.encode(Some(GpuFrame::from_texture(last)), false, 16).unwrap();
            let same = encoder.encode(Some(GpuFrame::from_texture(last)), false, 16).unwrap();
            println!(
                "  sharp pass (ordinary frame): {:.1} ms, {} bytes, key {}; unchanged again: {:.1} ms, {} bytes",
                ms(sharp.convert + sharp.encode),
                sharp.data.len(),
                sharp.key,
                ms(same.convert + same.encode),
                same.data.len()
            );
            // A typed word: a small area changes.
            let mut word = content(width, height, 120 * 24 % (30 * 24));
            for y in 300..316u32 {
                for x in 400..464u32 {
                    let at = usize::try_from((y * width + x) * 4).unwrap();
                    word[at..at + 3].copy_from_slice(&[0, 0, 0]);
                }
            }
            let typed = texture_with(&device, width, height, &word);
            let small = encoder.encode(Some(GpuFrame::from_texture(&typed)), false, 16).unwrap();
            println!("  a 64x16 change at QP 16: {:.1} ms, {} bytes", ms(small.convert + small.encode), small.data.len());
        }
    }

    // AVC420 in coloured text: how far 4:2:0 moves the colour of 1-pixel coloured strokes on
    // white, against the same text without colour, at the sharp quantiser.
    let (width, height) = (640u32, 360u32);
    let Some(mut encoder) = hardware_or_skip(|| GpuEncoder::for_capture(&gpu, width, height, EncoderChoice::Auto)) else { return };
    for (what, ink) in [("black", [0u8, 0, 0]), ("red", [200, 0, 0]), ("blue", [0, 0, 220]), ("green", [0, 140, 0])] {
        let text: Vec<u8> = pattern(width, height, 0)
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| if p[0] < 0x80 { [ink[2], ink[1], ink[0], 0xFF] } else { [0xFF, 0xFF, 0xFF, 0xFF] })
            .collect();
        let texture = texture_with(&device, width, height, &text);
        let frame = encoder.encode(Some(GpuFrame::from_texture(&texture)), true, 16).unwrap();
        let (rgba, stride) = decode(&mut decoder(), &frame.data);
        // Error at the strokes only (where the colour is).
        let (mut sum, mut count, mut max) = (0u64, 0u64, 0u8);
        for y in 40..height {
            for x in 0..width {
                let s = usize::try_from((y * width + x) * 4).unwrap();
                if text[s] == 0xFF && text[s + 1] == 0xFF {
                    continue;
                }
                let d = usize::try_from((y * stride + x) * 4).unwrap();
                for (decoded, source) in [(0, 2), (1, 1), (2, 0)] {
                    let diff = rgba[d + decoded].abs_diff(text[s + source]);
                    sum += u64::from(diff);
                    max = max.max(diff);
                }
                count += 3;
            }
        }
        println!("AVC420 {what} 1-pixel text at QP 16: mean channel error on the strokes {:.1}, max {max}", sum as f64 / count as f64);
    }
}
