use std::path::Path;

use belfry_scene::*;

fn sample() -> ImportReport {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample.bpres");
    import_xsplit_file(&path).expect("sample imports")
}

#[test]
fn scenes_in_order() {
    let r = sample();
    let names: Vec<_> = r.project.scenes.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["Welcome", "Sermon", "Lower third", "Slides"]);
    assert_eq!(r.project.name, "sample");
}

#[test]
fn welcome_scene_layers() {
    let r = sample();
    let s = &r.project.scenes[0];
    assert_eq!(s.layers.len(), 3);

    let bg = &s.layers[0];
    assert_eq!(bg.name, "Church background");
    assert_eq!(bg.source, SourceKind::Image { path: r"C:\Media\background.png".into() });
    assert_eq!(bg.rect, Rect::FULL);
    assert_eq!(bg.volume, 1.0); // "100" is read as percent

    let SourceKind::Text(t) = &s.layers[1].source else { panic!("title should be text") };
    assert_eq!(t.text, "Welcome to Sunday Service");
    assert_eq!(t.font, "Georgia");
    assert_eq!(t.color, 0xFFEE_AAFF);
    assert_eq!(t.align, TextAlign::Center);
    assert!(t.outline > 0.0);
    let rect = s.layers[1].rect;
    assert!((rect.x - 0.1).abs() < 1e-6 && (rect.w - 0.8).abs() < 1e-6 && (rect.h - 0.2).abs() < 1e-6);

    let cd = &s.layers[2];
    assert_eq!(cd.source, SourceKind::MediaFile { path: r"C:\Media\countdown.mp4".into(), looping: true });
    assert!(!cd.visible);
    assert_eq!(cd.volume, 0.5);
}

#[test]
fn sermon_scene_devices_and_nesting() {
    let r = sample();
    let s = &r.project.scenes[1];
    let cam = &s.layers[0];
    assert_eq!(cam.name, "Pulpit camera");
    assert_eq!(cam.source, SourceKind::Camera { device: "Logitech BRIO".into(), moniker: String::new() });
    assert!(cam.keep_aspect);
    assert!((cam.crop.left - 0.05).abs() < 1e-6 && (cam.crop.right - 0.05).abs() < 1e-6);

    assert_eq!(s.layers[1].source, SourceKind::AudioInput { device: "Microphone (USB Audio CODEC)".into() });
    assert!((s.layers[1].volume - 0.8).abs() < 1e-6);

    assert_eq!(s.layers[2].source, SourceKind::Scene { scene_id: "{33333333-3333-3333-3333-333333333333}".into() });
    let closure = r.project.scene_closure(&s.id);
    assert_eq!(closure.len(), 2);
}

#[test]
fn slides_scene_captures_and_unsupported() {
    let r = sample();
    let s = &r.project.scenes[3];
    assert_eq!(s.layers[0].source, SourceKind::Screen { display: r"\\.\DISPLAY2".into(), show_cursor: true });
    assert_eq!(s.layers[1].source, SourceKind::Window { title: "Lyrics Output".into(), executable: "lyrics.exe".into() });
    assert_eq!(s.layers[1].rotation, 90.0);
    assert_eq!(s.layers[2].source, SourceKind::Window { title: "Game Window".into(), executable: "game.exe".into() });
    assert_eq!(
        s.layers[3].source,
        SourceKind::Slideshow { paths: vec!["C:/Photos/a.jpg".into(), "C:/Photos/b.jpg".into()], seconds_per_image: 8.0, random: true }
    );
    assert_eq!(s.layers[4].source, SourceKind::Browser { url: "https://example.org/announcements".into() });
    assert_eq!(s.layers[5].source, SourceKind::NetworkStream { url: "rtmp://192.168.1.20/live/overflow".into(), delay_ms: 0 });
    assert_eq!(s.layers[6].source, SourceKind::Ndi { name: "CAMERA-PC (Cam 1)".into() });
    assert_eq!(
        s.layers[7].source,
        SourceKind::Playlist { paths: vec![r"C:\Hymns\one.mp4".into(), r"C:\Hymns\two.mp4".into()], looping: true }
    );
    assert!(matches!(s.layers[8].source, SourceKind::Unsupported { .. }));
}

#[test]
fn notes_explain_what_was_lost() {
    let r = sample();
    let msgs: Vec<String> = r.notes.iter().map(|n| format!("{} / {}: {}", n.scene, n.layer, n.message)).collect();
    let has = |needle: &str| msgs.iter().any(|m| m.contains(needle));
    assert!(has("Lyrics app: is rotated 90"), "{msgs:#?}");
    assert!(has("Game: was a game capture"), "{msgs:#?}");
    assert!(has("Announcements page: is a web page"), "{msgs:#?}");
    assert!(has("NDI cam: is an NDI source"), "{msgs:#?}");
    assert!(has("Mystery: could not be imported (XSplit item type 99)"), "{msgs:#?}");
}

#[test]
fn imported_project_round_trips_through_json() {
    let r = sample();
    let back = Project::from_json(&r.project.to_json()).unwrap();
    assert_eq!(back, r.project);
}

#[test]
fn dangling_scene_reference_is_reported() {
    let xml = r#"<configuration><placement name="A" id="a"><item type="11" name="ghost" item="nope"/></placement></configuration>"#;
    let r = import_xsplit(xml).unwrap();
    assert!(matches!(r.project.scenes[0].layers[0].source, SourceKind::Unsupported { .. }));
    assert!(r.notes[0].message.contains("not in this file"));
}
