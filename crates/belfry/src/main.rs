#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod settings;
mod ui_util;

use std::path::PathBuf;

fn print_import_report(path: &str) -> i32 {
    match belfry_scene::import_xsplit_file(std::path::Path::new(path)) {
        Ok(r) => {
            println!("{}: {} scene(s)", path, r.project.scenes.len());
            for s in &r.project.scenes {
                println!("  Scene \"{}\" ({} layers, bottom first)", s.name, s.layers.len());
                for l in &s.layers {
                    let rc = l.rect;
                    println!(
                        "    - {:<28} {:<26} x={:.3} y={:.3} w={:.3} h={:.3}{}",
                        l.name,
                        l.source.type_label(),
                        rc.x,
                        rc.y,
                        rc.w,
                        rc.h,
                        if l.visible { "" } else { "  (hidden)" }
                    );
                    if let belfry_scene::SourceKind::NetworkStream { delay_ms, .. } = &l.source {
                        if *delay_ms > 0 {
                            println!("        delayed by {delay_ms} ms");
                        }
                    }
                }
            }
            if r.notes.is_empty() {
                println!("Everything was imported.");
            } else {
                println!("Notes:");
                for n in &r.notes {
                    println!("  - {} / {}: {}", n.scene, n.layer, n.message);
                }
            }
            0
        }
        Err(e) => {
            eprintln!("{path}: {e}");
            1
        }
    }
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--check") => {
            let Some(file) = args.get(1) else {
                eprintln!("usage: belfry --check <file.bpres>");
                std::process::exit(2);
            };
            std::process::exit(print_import_report(file));
        }
        Some("--help") | Some("-h") => {
            println!("belfry [project.belfry.json | scenes.bpres]\nbelfry --check <file.bpres>   show what an XSplit file imports as");
            return;
        }
        _ => {}
    }
    let open = args.first().map(PathBuf::from);

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default().with_title("Belfry").with_inner_size([1440.0, 900.0]).with_min_inner_size([960.0, 600.0]),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native("Belfry", options, Box::new(move |cc| Ok(Box::new(app::BelfryApp::new(cc, open))))) {
        eprintln!("Belfry could not start: {e}");
        std::process::exit(1);
    }
}
