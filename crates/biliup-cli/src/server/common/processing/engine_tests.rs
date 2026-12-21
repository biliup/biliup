use super::super::encoding::{EncoderConfig, VideoEncoder};
use super::super::model::{DanmakuSettings, TimeInterval};
use super::*;

fn cpu_recipe() -> RenderRecipe {
    RenderRecipe {
        encoding: EncoderConfig {
            encoder: VideoEncoder::Libx264,
            device: None,
            ..Default::default()
        },
        ..Default::default()
    }
}
use sha2::{Digest, Sha256};

fn hash(path: &Path) -> Vec<u8> {
    Sha256::digest(std::fs::read(path).unwrap()).to_vec()
}

async fn fixture(path: &Path, color: &str, size: &str, codec: &str, audio: bool, duration: f64) {
    let mut command = crate::tools::ffmpeg_command();
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        &format!("color=c={color}:s={size}:r=30:d={duration}"),
    ]);
    if audio {
        command.args([
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:sample_rate=44100:duration={duration}"),
        ]);
    }
    command
        .args(["-c:v", codec, "-pix_fmt", "yuv420p", "-threads", "1", "-y"])
        .arg(path);
    let output = command.output().await.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn source(path: PathBuf, id: i64, start: i64, end: i64, from: i64, to: i64) -> SourceSpan {
    SourceSpan {
        segment_id: id,
        source_session_id: 0,
        path,
        danmaku_path: None,
        start_ms: start,
        end_ms: end,
        source_origin_ms: Some(100000 + start),
        trim_start_ms: from,
        trim_end_ms: to,
    }
}

async fn pixel(path: &Path, at: f64, x: usize, y: usize, width: usize) -> [u8; 3] {
    let output = crate::tools::ffmpeg_command()
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args([
            "-ss",
            &at.to_string(),
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pos = (y * width + x) * 3;
    output.stdout[pos..pos + 3].try_into().unwrap()
}

#[tokio::test]
async fn ffmpeg_combines_mixed_sources_timed_masks_and_images_without_touching_originals() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("first.mp4");
    let b = dir.path().join("second.avi");
    fixture(&a, "blue", "96x64", "libx264", true, 1.).await;
    fixture(&b, "green", "80x80", "mpeg4", false, 1.).await;
    let image_path = dir.path().join("cover.png");
    image::RgbaImage::from_pixel(8, 8, image::Rgba([255, 255, 0, 255]))
        .save(&image_path)
        .unwrap();
    let originals = (hash(&a), hash(&b), hash(&image_path));
    let settings = RenderRecipe {
        encoding: cpu_recipe().encoding,
        danmaku: DanmakuSettings::default(),
        regions: vec![
            MaskRegion {
                id: "solid".into(),
                effect_type: EffectType::Solid,
                color: "#ff0000".into(),
                x: 0.,
                y: 0.,
                width: 0.3,
                height: 0.3,
                intervals: vec![TimeInterval {
                    from_ms: 200,
                    to_ms: 600,
                }],
                ..Default::default()
            },
            MaskRegion {
                id: "image".into(),
                effect_type: EffectType::Image,
                asset_id: Some(1),
                x: 0.6,
                y: 0.1,
                width: 0.3,
                height: 0.3,
                intervals: vec![TimeInterval {
                    from_ms: 2100,
                    to_ms: 2500,
                }],
                ..Default::default()
            },
            MaskRegion {
                id: "mosaic".into(),
                effect_type: EffectType::Mosaic,
                x: 0.,
                y: 0.6,
                width: 0.3,
                height: 0.3,
                ..Default::default()
            },
            MaskRegion {
                id: "blur".into(),
                effect_type: EffectType::Blur,
                x: 0.4,
                y: 0.6,
                width: 0.3,
                height: 0.3,
                ..Default::default()
            },
        ],
    };
    let target = dir.path().join("result.mp4");
    let mut phases = vec![];
    let done = render(
        EngineRequest {
            sources: vec![
                source(a.clone(), 1, 0, 1000, 100, 1000),
                source(b.clone(), 2, 2000, 3000, 0, 800),
            ],
            settings,
            assets: HashMap::from([("1".into(), image_path.clone())]),
            output_path: target.clone(),
            font_path: None,
        },
        CancellationToken::new(),
        |progress| phases.push(progress),
    )
    .await
    .unwrap();
    assert_eq!((hash(&a), hash(&b), hash(&image_path)), originals);
    assert!(done.output_bytes > 1000);
    assert_eq!(done.encoder.as_deref(), Some("libx264"));
    assert!((done.duration_ms - 1700).abs() < 100, "{done:?}");
    assert!(phases.iter().any(|p| p.phase.contains("合成分段")));
    assert_eq!(phases.last().unwrap().ratio, Some(1.));
    assert!(
        phases
            .iter()
            .any(|p| p.phase.contains("合成分段") && p.fps.is_some() && p.speed.is_some()),
        "{phases:?}"
    );
    assert!(phases.iter().all(|p| p.total_ms == Some(1700)));
    assert!(
        phases
            .iter()
            .filter(|p| p.phase != "检测编码器")
            .all(|p| p.encoder.as_deref() == Some("libx264"))
    );
    assert_eq!(phases.last().unwrap().processed_ms, Some(1700));
    let info = probe(&target, &CancellationToken::new()).await.unwrap();
    assert_eq!((info.width, info.height, info.has_audio), (96, 64, true));
    let before = pixel(&target, 0.02, 8, 8, 96).await;
    let masked = pixel(&target, 0.3, 8, 8, 96).await;
    let after = pixel(&target, 0.65, 8, 8, 96).await;
    assert!(before[2] > 180 && after[2] > 180, "{before:?} {after:?}");
    assert!(masked[0] > 180 && masked[2] < 80, "{masked:?}");
    // Second square input is pillarboxed into the first canvas. Image x=.6
    // maps to frame x=54 after the contain transform.
    let picture = pixel(&target, 1.15, 58, 14, 96).await;
    let absent = pixel(&target, 1.55, 58, 14, 96).await;
    assert!(
        picture[0] > 180 && picture[1] > 180 && picture[2] < 80,
        "{picture:?}"
    );
    assert!(absent[0] < 80 && absent[1] > 60, "{absent:?}");
    assert!(!std::fs::read_dir(dir.path()).unwrap().any(|p| {
        p.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".biliup-")
    }));
}

/// Run on an opted-in GPU runner and exercise its explicit encoder through a
/// two-source render. Set BILIUP_TEST_ENCODER_DEVICE to select a device.
#[tokio::test]
async fn hardware_render() {
    let Ok(name) = std::env::var("BILIUP_TEST_ENCODER") else {
        return;
    };
    let encoder: VideoEncoder = serde_json::from_value(serde_json::Value::String(name.clone()))
        .unwrap_or_else(|_| panic!("unsupported BILIUP_TEST_ENCODER: {name}"));
    assert!(
        !matches!(encoder, VideoEncoder::Auto | VideoEncoder::Libx264),
        "choose an explicit GPU encoder"
    );
    let device = std::env::var("BILIUP_TEST_ENCODER_DEVICE")
        .ok()
        .filter(|s| !s.is_empty());
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("first.mp4");
    let b = dir.path().join("second.mp4");
    let is_qsv = encoder == VideoEncoder::H264Qsv;
    fixture(&a, "blue", "320x192", "libx264", true, 0.8).await;
    fixture(&b, "green", "256x192", "libx264", false, 0.8).await;
    let originals = (hash(&a), hash(&b));
    let target = dir.path().join("hardware.mp4");
    let image_path = dir.path().join("transparent-mask.png");
    let mut regions = vec![MaskRegion {
        id: "hardware-mask".into(),
        effect_type: if is_qsv {
            EffectType::Mosaic
        } else {
            EffectType::Solid
        },
        color: "#ff0000".into(),
        x: 0.1,
        y: 0.1,
        width: 0.3,
        height: 0.3,
        ..Default::default()
    }];
    if is_qsv {
        image::RgbaImage::from_fn(32, 32, |x, y| {
            if (4..28).contains(&x) && (4..28).contains(&y) {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([255, 0, 0, 0])
            }
        })
        .save(&image_path)
        .unwrap();
        regions.push(MaskRegion {
            id: "transparent-image-mask".into(),
            effect_type: EffectType::Image,
            asset_id: Some(1),
            opacity: 0.5,
            x: 0.55,
            y: 0.1,
            width: 0.3,
            height: 0.3,
            ..Default::default()
        });
    }
    let recipe = RenderRecipe {
        encoding: EncoderConfig {
            encoder,
            device: device.clone(),
            ..Default::default()
        },
        regions,
        ..Default::default()
    };
    let mut progress = vec![];
    let done = render(
        EngineRequest {
            sources: vec![
                source(a.clone(), 1, 0, 800, 0, 800),
                source(b.clone(), 2, 800, 1600, 0, 800),
            ],
            settings: recipe,
            assets: if is_qsv {
                HashMap::from([("1".into(), image_path)])
            } else {
                HashMap::new()
            },
            output_path: target.clone(),
            font_path: None,
        },
        CancellationToken::new(),
        |update| progress.push(update),
    )
    .await
    .unwrap();
    assert_eq!(done.encoder.as_deref(), Some(name.as_str()));
    if device.is_some() {
        assert_eq!(done.encoder_device, device);
    }
    assert!((done.duration_ms - 1600).abs() < 150, "{done:?}");
    assert_eq!((hash(&a), hash(&b)), originals);
    assert!(
        progress
            .iter()
            .filter(|p| p.phase != "检测编码器")
            .all(|p| p.encoder.as_deref() == Some(name.as_str()))
    );
    assert!(
        progress
            .iter()
            .any(|p| p.phase == "合成分段" && p.processed_ms.unwrap_or(0) > 800),
        "{progress:?}"
    );
    assert!(
        progress
            .iter()
            .any(|p| p.phase.contains("合成分段") && p.fps.is_some() && p.speed.is_some()),
        "{progress:?}"
    );
    let output_info = probe(&target, &CancellationToken::new()).await.unwrap();
    assert_eq!(
        (output_info.width, output_info.height, output_info.has_audio),
        (320, 192, true)
    );
    assert_eq!(output_info.frame_rate, "30/1");
    for at in [0.3, 1.1] {
        let masked = pixel(&target, at, 70, 40, 320).await;
        if is_qsv {
            let background_channel = if at < 0.8 { 2 } else { 1 };
            // FFmpeg's named green is RGB (0, 128, 0), whereas blue is (0, 0, 255).
            let source_level = if at < 0.8 { 255_i16 } else { 128_i16 };
            assert!(
                masked[background_channel] > 120,
                "QSV mosaic path changed source color at {at}: {masked:?}"
            );
            let image_interior = pixel(&target, at, 220, 40, 320).await;
            assert!(
                (i16::from(image_interior[0]) - 128).abs() < 25
                    && (i16::from(image_interior[background_channel]) - source_level / 2).abs()
                        < 25
                    && image_interior[if background_channel == 2 { 1 } else { 2 }] < 80,
                "translucent QSV image mask should blend with the source at {at}: {image_interior:?}"
            );
            let transparent_edge = pixel(&target, at, 179, 22, 320).await;
            assert!(
                (i16::from(transparent_edge[background_channel]) - source_level).abs() < 25
                    && transparent_edge[0] < 25,
                "transparent image pixels must preserve the source at {at}: {transparent_edge:?}"
            );
            // Between the mosaic and image ROIs, within both sources' visible canvas.
            let outside_roi = pixel(&target, at, 160, 40, 320).await;
            assert!(
                (i16::from(outside_roi[background_channel]) - source_level).abs() < 25
                    && outside_roi[0] < 25,
                "QSV image mask must not affect pixels outside its ROI at {at}: {outside_roi:?}"
            );
        } else {
            assert!(
                masked[0] > 160 && masked[2] < 100,
                "solid mask missing at {at}: {masked:?}"
            );
        }
    }
    let decoded = crate::tools::ffmpeg_command()
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-i",
        ])
        .arg(&target)
        .args(["-f", "null", "-"])
        .output()
        .await
        .unwrap();
    assert!(
        decoded.status.success(),
        "{}",
        String::from_utf8_lossy(&decoded.stderr)
    );
}

#[tokio::test]
async fn cancellation_reaps_children_and_never_publishes_partial_output() {
    let cancel = CancellationToken::new();
    let mut command = crate::tools::ffmpeg_command();
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-re",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=64x64:r=30",
        "-f",
        "null",
        "-",
    ]);
    let cancelling = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        cancelling.cancel();
    });
    let started = std::time::Instant::now();
    let error = run_process(command, &cancel, Duration::from_secs(10), |_, _| {})
        .await
        .unwrap_err();
    assert!(error.contains("取消"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn non_advancing_process_is_stopped_by_watchdog() {
    let mut command = crate::tools::ffmpeg_command();
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-re",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=64x64:r=30",
        "-f",
        "null",
        "-",
    ]);
    let error = run_process(
        command,
        &CancellationToken::new(),
        Duration::from_millis(100),
        |_, _| {},
    )
    .await
    .unwrap_err();
    assert!(error.contains("没有推进"), "{error}");
}

#[tokio::test]
async fn factory_ass_remains_in_flight_at_clip_start_and_preserves_xml() {
    // XML -> ASS is built in; preview and export share the external font bundle.
    if crate::tools::render_font().is_none() {
        crate::tools::note_skipped_test(
            "no render font: fetch it into crates/biliup-cli/assets/render-tools/fonts \
             (see assets/render-tools/README.txt) or set render_fonts_dir, to test the real libass export",
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("source.mp4");
    fixture(&original, "black", "320x180", "libx264", false, 12.).await;
    let xml = dir.path().join("source.xml");
    std::fs::write(&xml, "<i><recording_start_time_ms>100000</recording_start_time_ms><d p=\"8.000,1,25,16777215,108,0,0,0\">你好</d></i>").unwrap();
    let original_hash = (hash(&original), hash(&xml));
    let mut span = source(original.clone(), 1, 0, 12000, 10000, 11000);
    span.danmaku_path = Some(xml.clone());
    let mut recipe = cpu_recipe();
    recipe.danmaku.enabled = true;
    recipe.danmaku.font_size = 26.;
    recipe.danmaku.scroll_seconds = 4.;
    recipe.danmaku.opacity = 1.;
    let preview = preview(&span, &recipe, &CancellationToken::new())
        .await
        .unwrap();
    assert!(preview.ass.contains("\\move("), "{}", preview.ass);
    assert!(preview.ass.contains("你好"), "{}", preview.ass);
    assert!(
        preview.ass.contains("0:00:08.00,0:00:12.00"),
        "{}",
        preview.ass
    );
    assert!(!preview.estimated_timing);
    let target = dir.path().join("clip.mp4");
    let done = render(
        EngineRequest {
            sources: vec![span],
            settings: recipe,
            assets: HashMap::new(),
            output_path: target.clone(),
            font_path: crate::tools::render_font(),
        },
        CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!((hash(&original), hash(&xml)), original_hash);
    assert!((done.duration_ms - 1000).abs() < 100, "{done:?}");
    let frame = crate::tools::ffmpeg_command()
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(&target)
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .output()
        .await
        .unwrap();
    assert!(frame.status.success());
    let bright = frame
        .stdout
        .chunks_exact(3)
        .enumerate()
        .filter_map(|(i, p)| (p[0] > 160 && p[1] > 160 && p[2] > 160).then_some(i % 320))
        .collect::<Vec<_>>();
    assert!(
        bright.len() > 50,
        "first clip frame lost a comment that started before the in-point"
    );
    assert!(
        *bright.iter().max().unwrap() < 260 && *bright.iter().min().unwrap() > 60,
        "the pre-existing comment restarted at the right edge: {bright:?}"
    );

    // Compare with a same-clock libass reference: the first frame of a tail
    // export must show the same in-flight motion as rendering at segment t=10.
    let reference_dir = tempfile::tempdir().unwrap();
    std::fs::write(reference_dir.path().join("preview.ass"), &preview.ass).unwrap();
    let reference = crate::tools::ffmpeg_command()
        .current_dir(reference_dir.path())
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(&original)
        .args([
            "-vf",
            "ass=preview.ass",
            "-ss",
            "10",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-",
        ])
        .output()
        .await
        .unwrap();
    assert!(reference.status.success());
    let reference_bright = reference
        .stdout
        .chunks_exact(3)
        .enumerate()
        .filter_map(|(i, p)| (p[0] > 160 && p[1] > 160 && p[2] > 160).then_some(i % 320))
        .collect::<Vec<_>>();
    let center = |xs: &[usize]| xs.iter().sum::<usize>() as f64 / xs.len() as f64;
    assert!(
        (center(&bright) - center(&reference_bright)).abs() < 3.,
        "ASS motion changed across input seek"
    );
}

#[tokio::test]
async fn audio_delay_and_first_source_frame_rate_survive_export() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("delayed.mkv");
    let output = crate::tools::ffmpeg_command()
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=96x64:r=24:d=1",
        ])
        .args([
            "-itsoffset",
            "0.4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=0.6",
        ])
        .args([
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-c:a",
            "pcm_s16le",
            "-output_ts_offset",
            "5",
            "-y",
        ])
        .arg(&original)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let original_hash = hash(&original);
    let source_info = probe(&original, &CancellationToken::new()).await.unwrap();
    assert!((source_info.video_origin_seconds - 5.).abs() < 0.01);
    let target = dir.path().join("result.mp4");
    render(
        EngineRequest {
            sources: vec![source(original.clone(), 1, 0, 1000, 0, 1000)],
            settings: cpu_recipe(),
            assets: HashMap::new(),
            output_path: target.clone(),
            font_path: None,
        },
        CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(hash(&original), original_hash);
    let info = probe(&target, &CancellationToken::new()).await.unwrap();
    assert_eq!(info.frame_rate, "24/1");
    let audio = crate::tools::ffmpeg_command()
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(&target)
        .args([
            "-map", "0:a:0", "-f", "f32le", "-ac", "1", "-ar", "48000", "-",
        ])
        .output()
        .await
        .unwrap();
    assert!(audio.status.success());
    let samples: Vec<f32> = audio
        .stdout
        .chunks_exact(4)
        .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
        .collect();
    let rms = |from: usize, to: usize| {
        (samples[from..to]
            .iter()
            .map(|sample| (*sample as f64).powi(2))
            .sum::<f64>()
            / (to - from) as f64)
            .sqrt()
    };
    assert!(
        rms(2400, 9600) < 0.002,
        "originally delayed audio moved to the clip start"
    );
    assert!(rms(26000, 33000) > 0.04, "delayed tone is missing");
}

#[tokio::test]
async fn tail_seek_preserves_distinct_container_and_video_origins() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("offset.mkv");
    let output = crate::tools::ffmpeg_command()
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-itsoffset",
            "0.5",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=96x64:r=24:d=4,drawbox=color=blue:t=fill:enable='gte(t,2)'",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=4.5",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-g",
            "12",
            "-fps_mode",
            "passthrough",
            "-c:a",
            "pcm_s16le",
            "-output_ts_offset",
            "5",
            "-y",
        ])
        .arg(&original)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let original_hash = hash(&original);
    let media = probe(&original, &CancellationToken::new()).await.unwrap();
    assert!((media.format_start_seconds - 5.).abs() < 0.01);
    assert!((media.video_origin_seconds - 5.5).abs() < 0.01, "{media:?}");

    let target = dir.path().join("tail.mp4");
    let done = render(
        EngineRequest {
            sources: vec![source(original.clone(), 1, 0, 4000, 3000, 4000)],
            settings: cpu_recipe(),
            assets: HashMap::new(),
            output_path: target.clone(),
            font_path: None,
        },
        CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(hash(&original), original_hash);
    assert!((done.duration_ms - 1000).abs() < 100, "{done:?}");
    let info = probe(&target, &CancellationToken::new()).await.unwrap();
    assert_eq!(info.frame_rate, "24/1");
    assert!(info.video_origin_seconds.abs() < 0.05, "{info:?}");
    assert!(info.has_audio);
    let color = pixel(&target, 0., 48, 32, 96).await;
    assert!(color[2] > 180 && color[0] < 60, "{color:?}");
}

#[test]
fn ffmpeg_progress_is_parsed_as_a_complete_block() {
    let progress = FfmpegProgress::parse(
        "frame=32\nfps=29.97\nout_time_us=1234567\nout_time_ms=1234567\nspeed=2.5x\nprogress=continue\n",
    );
    assert_eq!(
        progress,
        FfmpegProgress {
            processed_ms: Some(1234),
            frames: Some(32),
            fps: Some(29.97),
            speed: Some(2.5)
        }
    );
    assert_eq!(
        FfmpegProgress::parse("out_time_ms=9000\nfps=NaN\nspeed=N/A\n"),
        FfmpegProgress {
            processed_ms: Some(9),
            frames: None,
            fps: None,
            speed: None
        }
    );
    assert_eq!(FfmpegProgress::parse("fps=-1\nspeed=infx\n").fps, None);
    let zero_clock = FfmpegProgress::parse("frame=24\nout_time_us=0\nfps=0.00\nspeed=0x\n")
        .with_elapsed("30/1", Duration::from_millis(200));
    assert_eq!(zero_clock.encoded_time("30/1"), 800);
    assert_eq!(zero_clock.fps, Some(120.));
    assert_eq!(zero_clock.speed, Some(4.));
}

#[tokio::test]
async fn native_hook_combines_masks_and_danmaku_using_recorded_origin_without_work_dirs() {
    use crate::server::infrastructure::models::hook_step::{
        HookStep, process_video_paths_with_source,
    };
    let dir = tempfile::Builder::new()
        .prefix("biliup 目录 [x],a;quote'")
        .tempdir()
        .unwrap();
    let input = dir.path().join("source.unmasked.mp4");
    fixture(&input, "black", "320x180", "libx264", true, 2.).await;
    let xml = dir.path().join("source.xml");
    std::fs::write(
        &xml,
        "<i recording_start_time_ms=\"100000\"><d p=\"11,5,25,16777215\">Native hook</d></i>",
    )
    .unwrap();
    let originals = (hash(&input), hash(&xml));
    let mut span = source(input.clone(), 2, 10_000, 12_000, 0, 2000);
    span.source_session_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    span.danmaku_path = Some(xml.clone());
    let mut recipe = cpu_recipe();
    recipe.danmaku.enabled = true;
    recipe.danmaku.font_size = 24.;
    recipe.danmaku.opacity = 1.;
    recipe.regions.push(MaskRegion {
        id: "red".into(),
        effect_type: EffectType::Solid,
        x: 0.,
        y: 0.75,
        width: 0.25,
        height: 0.25,
        color: "#ff0000".into(),
        ..Default::default()
    });
    let mut paths = vec![input.clone(), xml.clone()];
    process_video_paths_with_source(
        &mut paths,
        &[HookStep::Render { render: recipe }],
        Some(&span),
    )
    .await
    .unwrap();
    let output_dir =
        PathBuf::from(super::super::OUTPUT_DIR).join(span.source_session_id.to_string());
    assert_eq!(paths, vec![output_dir.join("source.mp4"), xml.clone()]);
    assert_eq!((hash(&input), hash(&xml)), originals);
    assert!(pixel(&paths[0], 1.1, 10, 160, 320).await[0] > 160);
    let frame = crate::tools::ffmpeg_command()
        .args(["-v", "error", "-ss", "1.1", "-i"])
        .arg(&paths[0])
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .output()
        .await
        .unwrap();
    assert!(frame.status.success());
    assert!(
        frame
            .stdout
            .chunks_exact(3)
            .filter(|p| p.iter().all(|c| *c > 150))
            .count()
            > 50,
        "the second segment's comment must be corrected from session time into local time"
    );
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        2,
        "the source directory contains only the original video and XML"
    );
    assert_eq!(
        std::fs::read_dir(&output_dir).unwrap().count(),
        1,
        "renders contains only the finished video, with no helper files or work directories"
    );
    std::fs::remove_file(&paths[0]).unwrap();
    std::fs::remove_dir(output_dir).unwrap();
}

#[test]
fn automatic_outputs_share_the_manual_render_root() {
    assert_eq!(
        automatic_output_path(Path::new("recordings/source.mp4"), 42),
        Path::new("recordings")
            .join("renders")
            .join("42")
            .join("source.processed.mp4")
    );
    assert_eq!(
        automatic_output_path(Path::new("recordings/source.unmasked.mp4"), 42),
        Path::new("recordings")
            .join("renders")
            .join("42")
            .join("source.mp4")
    );
    assert_eq!(
        automatic_output_path(Path::new("recordings/source.mp4"), 0),
        Path::new("recordings")
            .join("renders")
            .join("source.processed.mp4")
    );
    assert_eq!(
        automatic_output_path(Path::new("source.mp4"), 42),
        Path::new("renders").join("42").join("source.processed.mp4")
    );
    assert_eq!(
        automatic_output_path(Path::new("./source.unmasked.mp4"), 42),
        Path::new("renders").join("42").join("source.mp4")
    );

    // Direct children of `std::env::temp_dir()` (including custom-prefixed TempDirs)
    // keep the shared `renders/` root in unit tests, whereas subdirectories inside a
    // TempDir (e.g. `temp.path().join("recordings")`) anchor at `<recording_dir>/renders`.
    let custom_temp = tempfile::Builder::new()
        .prefix("biliup 目录 [x],a;quote'")
        .tempdir()
        .unwrap();
    assert_eq!(
        resolve_render_output_root(&custom_temp.path().join("source.unmasked.mp4")),
        PathBuf::from("renders")
    );
    assert_eq!(
        automatic_output_path(&custom_temp.path().join("source.unmasked.mp4"), 99),
        Path::new("renders").join("99").join("source.mp4")
    );
    let nested_rec = custom_temp.path().join("recordings");
    assert_eq!(
        resolve_render_output_root(&nested_rec.join("source.unmasked.mp4")),
        nested_rec.join("renders")
    );
}

#[tokio::test]
async fn hook_render_loads_managed_image_mask_assets_and_writes_under_recording_dir() {
    use crate::server::infrastructure::models::hook_step::{
        HookStep, process_video_paths_with_source,
    };

    let temp = tempfile::tempdir().unwrap();
    let recording_dir = temp.path().join("recordings");
    std::fs::create_dir_all(&recording_dir).unwrap();
    let input = recording_dir.join("segment.unmasked.mp4");

    // Create a solid bright green PNG mask in `<recording_dir>/renders/assets/77/9-<sha256>.png`.
    let mut png_bytes = Vec::new();
    let green_img = image::RgbImage::from_pixel(64, 64, image::Rgb([0, 255, 0]));
    green_img
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    let digest = format!("{:x}", Sha256::digest(&png_bytes));
    let asset_dir = recording_dir.join("renders").join("assets").join("77");
    std::fs::create_dir_all(&asset_dir).unwrap();
    let asset_path = asset_dir.join(format!("9-{digest}.png"));
    std::fs::write(&asset_path, &png_bytes).unwrap();

    let mut recipe = cpu_recipe();
    recipe.regions.push(MaskRegion {
        id: "img-mask".into(),
        effect_type: EffectType::Image,
        x: 0.0,
        y: 0.0,
        width: 0.5,
        height: 0.5,
        asset_id: Some(9),
        opacity: 1.0,
        ..Default::default()
    });

    // Always verify managed asset lookup, canonical confinement, and SHA-256 verification.
    let resolved = resolve_hook_render_assets(&recipe, &recording_dir.join("renders"), 77)
        .await
        .unwrap();
    assert_eq!(resolved.get("9"), Some(&asset_path.canonicalize().unwrap()));
    let missing_recipe = RenderRecipe {
        regions: vec![MaskRegion {
            id: "missing".into(),
            effect_type: EffectType::Image,
            asset_id: Some(999),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(
        resolve_hook_render_assets(&missing_recipe, &recording_dir.join("renders"), 77)
            .await
            .is_err()
    );

    if crate::tools::ffmpeg_command()
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok()
    {
        fixture(&input, "black", "320x180", "libx264", false, 1.0).await;
        let mut span = source(input.clone(), 1, 0, 1000, 0, 1000);
        span.source_session_id = 77;

        let mut paths = vec![input.clone()];
        process_video_paths_with_source(
            &mut paths,
            &[HookStep::Render {
                render: recipe.clone(),
            }],
            Some(&span),
        )
        .await
        .unwrap();

        let expected_output = recording_dir.join("renders").join("77").join("segment.mp4");
        assert_eq!(paths, vec![expected_output.clone()]);
        assert!(expected_output.exists());

        let masked_px = pixel(&expected_output, 0.2, 40, 30, 320).await;
        assert!(
            masked_px[1] > 180 && masked_px[0] < 60 && masked_px[2] < 60,
            "expected green overlaid image mask pixel, got {masked_px:?}"
        );
        let unmasked_px = pixel(&expected_output, 0.2, 260, 140, 320).await;
        assert!(
            unmasked_px.iter().all(|&c| c < 40),
            "expected untouched black background pixel, got {unmasked_px:?}"
        );
    }

    // Tampered asset contents must fail SHA-256 integrity verification.
    std::fs::write(&asset_path, b"corrupted").unwrap();
    let tampered_err = resolve_hook_render_assets(&recipe, &recording_dir.join("renders"), 77)
        .await
        .unwrap_err();
    assert!(tampered_err.contains("内容发生变化"), "{tampered_err}");
}

#[tokio::test]
async fn native_hook_cannot_publish_quarantined_footage_when_masks_were_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.unmasked.mp4");
    std::fs::write(&input, b"preserve original").unwrap();
    let error = process_video(&input, None, &RenderRecipe::default(), None)
        .await
        .unwrap_err();
    assert!(error.contains("遮挡"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert_eq!(std::fs::read(&input).unwrap(), b"preserve original");
}

#[tokio::test]
async fn probe_dimensions_falls_back_to_1080p_without_ffmpeg_on_exotic_container() {
    let dir = tempfile::tempdir().unwrap();
    let exotic = dir.path().join("unknown.bin");
    std::fs::write(&exotic, b"not-flv-mp4-or-ts-payload").unwrap();
    let cancel = CancellationToken::new();
    let dims = probe_dimensions_with(&exotic, &cancel, false).await.unwrap();
    assert_eq!(dims, (1920, 1080));
}
