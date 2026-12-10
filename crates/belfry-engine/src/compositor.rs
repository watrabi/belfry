//! Draws a scene (and any scenes nested in it) into a frame.

use std::sync::Arc;

use belfry_scene::{Canvas, Layer, Project, Scene, SourceKind};

use crate::frame::{Frame, PxRect};

/// Supplies the current picture for a layer.
pub trait VideoProvider {
    /// `canvas_size` is the layer's size in canvas pixels (used to render
    /// text crisply). `program` is false for the preview, where placeholders
    /// for missing or unsupported sources may be shown.
    fn video(&self, layer: &Layer, canvas_size: (u32, u32), program: bool) -> Option<Arc<Frame>>;
}

const MAX_NESTING: u32 = 8;

/// Clear `out` to black and draw `scene_id` into it.
pub fn composite(project: &Project, scene_id: &str, provider: &dyn VideoProvider, out: &mut Frame, program: bool) {
    out.fill(0x0000_00FF);
    let Some(scene) = project.scene(scene_id) else { return };
    let vp = out.bounds();
    draw_scene(project, scene, provider, out, vp, vp, 1.0, 0, program, &project.canvas);
}

#[allow(clippy::too_many_arguments)]
fn draw_scene(
    project: &Project,
    scene: &Scene,
    provider: &dyn VideoProvider,
    out: &mut Frame,
    viewport: PxRect,
    clip: PxRect,
    opacity: f32,
    depth: u32,
    program: bool,
    canvas: &Canvas,
) {
    if depth > MAX_NESTING {
        return;
    }
    for layer in &scene.layers {
        if !layer.visible || !layer.source.has_video() || layer.opacity <= 0.0 {
            continue;
        }
        let dst = PxRect {
            x: viewport.x + layer.rect.x * viewport.w,
            y: viewport.y + layer.rect.y * viewport.h,
            w: layer.rect.w * viewport.w,
            h: layer.rect.h * viewport.h,
        };
        if dst.w <= 0.0 || dst.h <= 0.0 {
            continue;
        }
        let alpha = opacity * layer.opacity;
        if let SourceKind::Scene { scene_id } = &layer.source {
            if let Some(child) = project.scene(scene_id) {
                if child.id != scene.id {
                    draw_scene(project, child, provider, out, dst, clip.intersect(&dst), alpha, depth + 1, program, canvas);
                }
            }
            continue;
        }
        // Sources are laid out at the size they would have in a full-size
        // canvas, so text in a nested scene keeps its line breaks and is
        // just drawn smaller.
        let canvas_size = ((layer.rect.w * canvas.width as f32).round().max(1.0) as u32, (layer.rect.h * canvas.height as f32).round().max(1.0) as u32);
        let Some(frame) = provider.video(layer, canvas_size, program) else { continue };
        let (fw, fh) = (frame.width as f32, frame.height as f32);
        let c = layer.crop;
        let src = PxRect {
            x: c.left * fw,
            y: c.top * fh,
            w: (fw * (1.0 - c.left - c.right)).max(1.0),
            h: (fh * (1.0 - c.top - c.bottom)).max(1.0),
        };
        let mut target = dst;
        if layer.keep_aspect {
            let a = src.w / src.h;
            if dst.w / dst.h > a {
                let w = dst.h * a;
                target = PxRect { x: dst.x + (dst.w - w) / 2.0, w, ..dst };
            } else {
                let h = dst.w / a;
                target = PxRect { y: dst.y + (dst.h - h) / 2.0, h, ..dst };
            }
        }
        out.draw_scaled(&frame, src, target, clip, alpha);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use belfry_scene::*;
    use std::collections::HashMap;

    struct Solid(HashMap<String, Arc<Frame>>);
    impl VideoProvider for Solid {
        fn video(&self, layer: &Layer, _: (u32, u32), _: bool) -> Option<Arc<Frame>> {
            self.0.get(&layer.id).cloned()
        }
    }

    fn project() -> (Project, Solid) {
        let mut p = Project::default();
        p.canvas = Canvas { width: 100, height: 100, fps: 30 };
        let s = &mut p.scenes[0];
        let mut bg = Layer::new("bg", "bg", SourceKind::Color { rgba: 0 });
        bg.rect = Rect::FULL;
        let mut pip = Layer::new("pip", "pip", SourceKind::Color { rgba: 0 });
        pip.rect = Rect { x: 0.5, y: 0.5, w: 0.5, h: 0.5 };
        s.layers = vec![bg, pip];
        let mut m = HashMap::new();
        m.insert("bg".to_string(), Arc::new(Frame::solid(10, 10, 0x0000FFFF)));
        m.insert("pip".to_string(), Arc::new(Frame::solid(10, 10, 0xFF0000FF)));
        (p, Solid(m))
    }

    #[test]
    fn layers_stack_bottom_to_top() {
        let (p, prov) = project();
        let mut out = Frame::new(100, 100);
        composite(&p, "scene-1", &prov, &mut out, true);
        assert_eq!(out.pixel(10, 10), [0, 0, 255, 255]);
        assert_eq!(out.pixel(75, 75), [255, 0, 0, 255]);
    }

    #[test]
    fn hidden_layers_and_reordering() {
        let (mut p, prov) = project();
        p.scenes[0].layers[1].visible = false;
        let mut out = Frame::new(100, 100);
        composite(&p, "scene-1", &prov, &mut out, true);
        assert_eq!(out.pixel(75, 75), [0, 0, 255, 255]);
        p.scenes[0].layers[1].visible = true;
        p.scenes[0].send_to_back("pip");
        composite(&p, "scene-1", &prov, &mut out, true);
        assert_eq!(out.pixel(75, 75), [0, 0, 255, 255]);
    }

    #[test]
    fn half_size_preview_matches_layout() {
        let (p, prov) = project();
        let mut out = Frame::new(50, 50);
        composite(&p, "scene-1", &prov, &mut out, false);
        assert_eq!(out.pixel(40, 40), [255, 0, 0, 255]);
        assert_eq!(out.pixel(20, 20), [0, 0, 255, 255]);
    }

    #[test]
    fn keep_aspect_letterboxes() {
        let (mut p, mut prov) = project();
        prov.0.insert("pip".into(), Arc::new(Frame::solid(20, 10, 0xFF0000FF))); // 2:1
        p.scenes[0].layers[1].rect = Rect::FULL;
        p.scenes[0].layers[1].keep_aspect = true;
        let mut out = Frame::new(100, 100);
        composite(&p, "scene-1", &prov, &mut out, true);
        assert_eq!(out.pixel(50, 10), [0, 0, 255, 255]); // bar shows the layer below
        assert_eq!(out.pixel(50, 50), [255, 0, 0, 255]);
    }

    #[test]
    fn nested_scene_draws_inside_its_rect() {
        let (mut p, prov) = project();
        let mut inner = Scene::new("inner", "Inner");
        inner.layers.push(Layer::new("pip", "red", SourceKind::Color { rgba: 0 }));
        p.scenes.push(inner);
        let mut nest = Layer::new("n", "nest", SourceKind::Scene { scene_id: "inner".into() });
        nest.rect = Rect { x: 0.0, y: 0.0, w: 0.25, h: 0.25 };
        p.scenes[0].layers = vec![p.scenes[0].layers[0].clone(), nest];
        let mut out = Frame::new(100, 100);
        composite(&p, "scene-1", &prov, &mut out, true);
        assert_eq!(out.pixel(10, 10), [255, 0, 0, 255]);
        assert_eq!(out.pixel(30, 30), [0, 0, 255, 255]);
    }

    #[test]
    fn self_nesting_does_not_loop() {
        let (mut p, prov) = project();
        p.scenes[0].layers.push(Layer::new("me", "me", SourceKind::Scene { scene_id: "scene-1".into() }));
        let mut out = Frame::new(10, 10);
        composite(&p, "scene-1", &prov, &mut out, true);
    }
}
