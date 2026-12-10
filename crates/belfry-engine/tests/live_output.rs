//! End-to-end test with a real ffmpeg: play a media file inside a layered
//! scene, stream it to two local RTMP servers at once while recording, take
//! a screenshot, and check what arrived. Skipped when ffmpeg is missing.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use belfry_engine::engine::save_png;
use belfry_engine::output::{Destination, EncoderSettings, OutputConfig, Platform};
use belfry_engine::Engine;
use belfry_scene::*;

fn have_ffmpeg() -> bool {
    Command::new("ffmpeg").arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// ffmpeg acting as an RTMP server that saves what it receives.
fn rtmp_server(port: u16, out: &Path) -> Child {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-listen", "1", "-i"])
        .arg(format!("rtmp://127.0.0.1:{port}/live/testkey"))
        .args(["-c", "copy"])
        .arg(out)
        .stdin(Stdio::null())
        .spawn()
        .expect("start rtmp server")
}

fn probe(path: &Path) -> String {
    let o = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_type,codec_name,width,height:format=duration", "-of", "compact"])
        .arg(path)
        .output()
        .expect("ffprobe");
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn duration_of(probe: &str) -> f32 {
    probe.split("duration=").nth(1).and_then(|s| s.trim().split(|c: char| !(c.is_ascii_digit() || c == '.')).next()).and_then(|s| s.parse().ok()).unwrap_or(0.0)
}

#[test]
fn stream_to_two_servers_and_record() {
    if !have_ffmpeg() {
        eprintln!("ffmpeg not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("clip.mp4");
    let ok = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=30", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-t", "3", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest"])
        .arg(&media)
        .status()
        .unwrap()
        .success();
    assert!(ok, "could not make the test clip");

    let mut project = Project::default();
    project.canvas = Canvas { width: 640, height: 360, fps: 30 };
    let scene = &mut project.scenes[0];
    scene.layers.push(Layer::new("bg", "Background", SourceKind::Color { rgba: 0x203060FF }));
    let mut clip = Layer::new("clip", "Clip", SourceKind::MediaFile { path: media.to_string_lossy().into_owned(), looping: true });
    clip.rect = Rect { x: 0.5, y: 0.0, w: 0.5, h: 0.5 };
    scene.layers.push(clip);
    let mut title = Layer::new("title", "Title", SourceKind::Text(TextStyle { text: "Sunday Service".into(), size: 36.0, ..Default::default() }));
    title.rect = Rect { x: 0.0, y: 0.75, w: 1.0, h: 0.25 };
    scene.layers.push(title);

    let engine = Engine::start(project, None);

    // Wait for the clip to produce frames.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let running = engine.shared.inputs.lock().values().any(|s| matches!(s, belfry_engine::ffmpeg::InputState::Running { width, .. } if *width > 0));
        if running {
            break;
        }
        assert!(Instant::now() < deadline, "clip never started: {:?}", engine.log().lines());
        std::thread::sleep(Duration::from_millis(100));
    }

    let (p1, p2) = (free_port(), free_port());
    let (o1, o2, rec) = (dir.path().join("a.flv"), dir.path().join("b.flv"), dir.path().join("rec.mkv"));
    let mut s1 = rtmp_server(p1, &o1);
    let mut s2 = rtmp_server(p2, &o2);
    std::thread::sleep(Duration::from_millis(800));
    let dest = |port: u16, name: &str| Destination {
        name: name.into(),
        platform: Platform::CustomRtmp,
        server: format!("rtmp://127.0.0.1:{port}/live"),
        key: "testkey".into(),
        enabled: true,
    };
    engine.start_output(OutputConfig {
        destinations: vec![dest(p1, "Server A"), dest(p2, "Server B")],
        record_to: Some(rec.clone()),
        encoder: EncoderSettings { video_kbps: 1500, ..Default::default() },
    });
    std::thread::sleep(Duration::from_secs(4));

    // Audio from the clip should be on the meters and in the master mix.
    let meters = engine.shared.meters.lock().clone();
    let clip_meter = meters.iter().find(|m| m.label == "Clip").expect("clip meter");
    assert!(clip_meter.live);
    let master = *engine.shared.master.lock();
    assert!(master.peak_db()[0] > -30.0, "master too quiet: {master:?}");
    let stats = engine.shared.output.lock().clone().expect("output stats");
    assert!(stats.running, "output not running: {stats:?} {:?}", engine.log().lines());

    // Screenshot of the live output.
    let shot: PathBuf = dir.path().join("shot.png");
    engine.screenshot(shot.clone());
    std::thread::sleep(Duration::from_millis(500));

    engine.stop_output();
    std::thread::sleep(Duration::from_secs(2));
    for s in [&mut s1, &mut s2] {
        let deadline = Instant::now() + Duration::from_secs(10);
        while s.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = s.kill();
    }
    let log = engine.log().lines();
    drop(engine);

    for out in [&o1, &o2, &rec] {
        let p = probe(out);
        assert!(p.contains("codec_name=h264") && p.contains("width=640") && p.contains("height=360"), "{}: {p}\nlog: {log:?}", out.display());
        assert!(p.contains("codec_name=aac"), "{}: {p}", out.display());
        assert!(duration_of(&p) > 2.0, "{} too short: {p}", out.display());
    }

    let img = image::open(&shot).expect("screenshot written").to_rgba8();
    assert_eq!(img.dimensions(), (640, 360));
    // Background colour on the left, test pattern (not background) on the right.
    assert_eq!(img.get_pixel(10, 10).0, [0x20, 0x30, 0x60, 0xFF]);
    assert_ne!(img.get_pixel(480, 90).0, [0x20, 0x30, 0x60, 0xFF]);
    let _ = save_png; // re-exported helper is part of the public API
}
