use super::*;
#[test]
fn ppm_capture_resizes_and_only_encodes_for_jpeg_consumers() -> Result<()> {
    let dims = Arc::new(RwLock::new((0, 0)));
    let screen = Screen {
        width: 54,
        height: 120,
        ink: false,
    };
    let mut ppm = b"P6\n108 240\n255\n".to_vec();
    ppm.extend([255, 120, 20].repeat(108 * 240));
    let jpeg = prepare_frame_from_ppm(ppm.clone(), screen, Some(dims.clone()))?.jpeg()?;
    assert_eq!(*dims.read().unwrap(), (108, 240));
    assert_eq!(
        image::load_from_memory(&jpeg)?.to_rgb8().dimensions(),
        (54, 120)
    );
    let raw = prepare_frame_from_ppm(ppm.clone(), screen, None)?;
    assert!(matches!(raw, VideoFrame{width:54,height:120, data,..} if data[..3] == [255,120,20]));
    assert!(prepare_frame_from_ppm(vec![], screen, Some(dims)).is_err());
    Ok(())
}

#[test]
fn encode_rgba_produces_rgb_jpeg_and_updates_dimensions() -> Result<()> {
    let dims = Arc::new(RwLock::new((0, 0)));
    let screen = scale_screen(1920, 1080)?;
    let image = RgbaImage::from_pixel(320, 180, image::Rgba([40, 160, 220, 255]));
    let jpeg = encode_rgba(image, screen, Some(dims.clone()))?;
    assert_eq!(*dims.read().unwrap(), (320, 180));
    let decoded = image::load_from_memory(&jpeg)?.to_rgb8();
    assert_eq!(decoded.dimensions(), (1280, 720));
    Ok(())
}

#[test]
fn native_raw_avoids_jpeg_roundtrip_and_stills_use_jpeg() -> Result<()> {
    use crate::frame::RawPixelFormat;

    let dims = Arc::new(RwLock::new((0, 0)));
    let screen = Screen {
        width: 64,
        height: 32,
        ink: true,
    };
    let rgba = RgbaImage::from_pixel(64, 32, image::Rgba([12, 134, 245, 255]));
    let raw = prepare_frame_from_rgba(&rgba, screen, Some(dims.clone()))?;
    assert_eq!(*dims.read().unwrap(), (64, 32));
    match raw {
        VideoFrame {
            format: RawPixelFormat::Rgb24,
            width: 64,
            height: 32,
            data,
        } => {
            // Exact RGB pixels with zero lossy JPEG quantization.
            assert_eq!(data.len(), 64 * 32 * 3);
            assert!(
                data.as_chunks::<3>()
                    .0
                    .iter()
                    .all(|&px| px == [12, 134, 245])
            );
        }
        other => bail!("expected exact RGB24 raw frame, got {other:?}"),
    }

    // Snapshots use JPEG from the same pixels.
    assert!(
        prepare_frame_from_rgba(&rgba, screen, None)?
            .jpeg()?
            .starts_with(&[0xff, 0xd8])
    );

    Ok(())
}

#[test]
fn capture_remains_clone_send_sync() {
    fn assert_traits<T: Clone + Send + Sync>() {}
    assert_traits::<Capture>();
    assert_traits::<DisplayTarget>();
}
