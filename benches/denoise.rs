// Denoiser quality: tone-mapped RMS (8-bit units) against a long still
// accumulation at the final pose, after an orbit and while holding still after
// it, plus the frame-to-frame change while orbiting. Saves PNGs to OUT
// (default target/denoise).
//
//   cargo bench --bench denoise
//   FRAMES=32 ORBIT=0.02 REFERENCE=256 TRACED=1 LINES=1 cargo bench --bench denoise
//   SETTLE=256 cargo bench --bench denoise  # accumulate this many samples before orbiting
//   ORBIT=0 ZOOM=-0.02 cargo bench --bench denoise  # zoom in (log distance per frame)

mod harness;

use std::path::PathBuf;

use glam::Vec2;
use harness::Bench;
use pollster::FutureExt;
use vibrant::{renderer::denoise::DenoiseInput, surface::color::ColorBuffer};
use wgpu::{
    BufferDescriptor, BufferUsages, Extent3d, Origin3d, RenderPassDescriptor, TexelCopyBufferInfo,
    TexelCopyBufferLayout, TexelCopyTextureInfo, TextureAspect,
};

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn halton(mut index: u32, base: u32) -> f32 {
    let (mut f, mut result) = (1.0, 0.0);
    while index > 0 {
        f /= base as f32;
        result += f * (index % base) as f32;
        index /= base;
    }
    result
}

/// The app's jitter for the `n`-th accumulated sample; none while moving.
fn jitter(n: u32) -> Vec2 {
    if n <= 1 {
        return Vec2::ZERO;
    }
    Vec2::new(halton(n, 2) - 0.5, halton(n, 3) - 0.5)
}

fn trace(b: &Bench, sample: u32, jitter: Vec2) {
    b.asset
        .environment
        .update(&b.gpu, &b.controller, jitter, sample);
    b.time_pass(|cmd| {
        b.clear.dispatch(cmd, b.frame.color());
        cmd.begin_render_pass(&RenderPassDescriptor {
            label: Some("line/depth_clear"),
            color_attachments: &[
                Some(b.frame.line_depth().attachment_clear_far()),
                Some(b.frame.motion_depth().attachment_clear_far()),
            ],
            ..Default::default()
        });
        b.line_render
            .dispatch(&b.gpu, cmd, &b.asset, &b.controller, &b.frame);
        if env("SKIP_VOLUME", 0) == 0 {
            b.volume_render
                .dispatch(&b.gpu, cmd, &b.asset, &b.controller, &b.frame);
        }
    });
}

/// Folds the fresh sample in as the `n`-th (from 1); returns the mean.
fn accumulate(b: &Bench, n: u32) -> &ColorBuffer {
    let (prev, next) = (
        b.frame.accum(0, (n as usize + 1) % 2),
        b.frame.accum(0, n as usize % 2),
    );
    b.accumulate_buffer.set_sample(&b.gpu, n - 1);
    b.time_pass(|cmd| {
        b.accumulate
            .accumulate(cmd, &b.accumulate_buffer, &b.frame, prev, next)
    });
    next
}

/// `spp` samples of this pose, averaged when more than one.
fn trace_spp(b: &Bench, sample: u32, spp: u32) -> &ColorBuffer {
    if spp <= 1 {
        trace(b, sample, Vec2::ZERO);
        return b.frame.color();
    }
    let mut mean = b.frame.color();
    for j in 0..spp {
        trace(b, sample * spp + j, Vec2::ZERO);
        mean = accumulate(b, j + 1);
    }
    mean
}

fn denoise(
    b: &Bench,
    scene: &ColorBuffer,
    mean: &ColorBuffer,
    samples: u32,
    changed: bool,
    reshaped: bool,
    reset: bool,
) {
    b.time_pass(|cmd| {
        b.denoise.borrow_mut().dispatch(
            &b.gpu,
            cmd,
            &b.controller,
            &b.frame,
            DenoiseInput {
                scene,
                mean,
                samples,
                changed,
                reshaped,
                reset,
            },
        );
    });
}

/// The SDR present of `scene` (or the denoised result), saved as `name`.
/// `samples` sets the present's low-sample blur as the app does.
fn export(b: &Bench, scene: Option<&ColorBuffer>, samples: u32, name: &str) -> Vec<u8> {
    let denoise = b.denoise.borrow();
    let scene = scene.unwrap_or_else(|| denoise.output().expect("denoised"));
    b.present.set_uniform(&b.gpu, 1.0, samples);
    b.time_pass(|cmd| {
        b.present
            .export(cmd, scene, &b.frame, b.frame.export().view())
    });

    let out = PathBuf::from(env("OUT", "target/denoise".to_string()));
    std::fs::create_dir_all(&out).unwrap();
    b.gpu
        .save(
            out.join(format!("{name}.png")),
            b.frame.export().texture(),
            b.controller.viewport(),
        )
        .block_on();

    read_texture(b, b.frame.export().texture())
}

fn read_texture(b: &Bench, texture: &wgpu::Texture) -> Vec<u8> {
    let (width, height) = (texture.width(), texture.height());
    let row = (width * 4).div_ceil(256) * 256;
    let buffer = b.gpu.device().create_buffer(&BufferDescriptor {
        label: None,
        size: (row * height) as u64,
        usage: BufferUsages::COPY_DST | BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    b.time_pass(|cmd| {
        cmd.copy_texture_to_buffer(
            TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: Origin3d::ZERO,
                aspect: TextureAspect::All,
            },
            TexelCopyBufferInfo {
                buffer: &buffer,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: None,
                },
            },
            Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        )
    });
    let raw = b
        .gpu
        .read_buffer::<u8>(&buffer)
        .block_on()
        .expect("readback");
    raw.chunks(row as usize)
        .flat_map(|line| line[..(width * 4) as usize].to_vec())
        .collect()
}

fn rms(a: &[u8], b: &[u8]) -> f32 {
    let (sum, count) = a
        .chunks(4)
        .zip(b.chunks(4))
        .flat_map(|(a, b)| (0..3).map(move |c| a[c] as f32 - b[c] as f32))
        .fold((0.0, 0), |(sum, count), d| (sum + d * d, count + 1));
    (sum / count as f32).sqrt()
}

/// How much more the error against `reference` correlates with its horizontal
/// neighbour than its vertical one: streaks along the (horizontal) orbit.
fn streaks(image: &[u8], reference: &[u8], width: usize) -> f32 {
    let error: Vec<f32> = image
        .chunks(4)
        .zip(reference.chunks(4))
        .map(|(a, b)| (0..3).map(|c| a[c] as f32 - b[c] as f32).sum::<f32>() / 3.0)
        .collect();
    let height = error.len() / width;
    let correlation = |dx: usize, dy: usize| {
        let (mut product, mut square) = (0.0, 0.0);
        for y in 0..height - dy {
            for x in 0..width - dx {
                let e = error[y * width + x];
                product += e * error[(y + dy) * width + x + dx];
                square += e * e;
            }
        }
        product / square
    };
    correlation(1, 0) - correlation(0, 1)
}

/// Edge energy (mean absolute Laplacian of luma) relative to `reference`'s:
/// 1 is as sharp, below is blurrier, above is noisier.
fn detail(image: &[u8], reference: &[u8], width: usize) -> f32 {
    let energy = |image: &[u8]| {
        let luma: Vec<f32> = image
            .chunks(4)
            .map(|p| (p[0] as f32 + p[1] as f32 + p[2] as f32) / 3.0)
            .collect();
        let height = luma.len() / width;
        let mut sum = 0.0;
        for y in 1..height - 1 {
            for x in 1..width - 1 {
                let i = y * width + x;
                sum +=
                    (4.0 * luma[i] - luma[i - 1] - luma[i + 1] - luma[i - width] - luma[i + width])
                        .abs();
            }
        }
        sum
    };
    energy(image) / energy(reference)
}

/// Pixels per million whose mean channel error against `reference` exceeds
/// 48 levels: specks and streaks.
fn outliers(image: &[u8], reference: &[u8]) -> f32 {
    let (count, total) = image
        .chunks(4)
        .zip(reference.chunks(4))
        .map(|(a, b)| {
            (0..3)
                .map(|c| (a[c] as f32 - b[c] as f32).abs())
                .sum::<f32>()
                / 3.0
        })
        .fold((0, 0), |(count, total), e| {
            (count + (e > 48.0) as u32, total + 1)
        });
    1e6 * count as f32 / total as f32
}

fn main() {
    let mut b = harness::setup();
    let frames: u32 = env("FRAMES", 32);
    let orbit: f32 = env("ORBIT", 0.02);
    let zoom: f32 = env("ZOOM", 0.0);
    let references: u32 = env("REFERENCE", 256);

    b.controller.settings_mut().ray_traced = env("TRACED", 0) != 0;
    if env("LINES", 0) != 0 {
        for volume in &mut b.asset.volumes {
            volume.settings_mut().visible = false;
        }
        b.asset.update(&b.gpu, &mut b.controller);
    }
    // NOLINES=1 hides the tractogram.
    if env("NOLINES", 0) != 0 {
        if let Some(line) = &mut b.asset.line {
            for settings in line.settings_mut() {
                settings.visible = false;
            }
            line.update_settings(&b.gpu);
        }
        b.asset.update(&b.gpu, &mut b.controller);
        b.relight();
    }
    b.controller.camera_mut().rotate(0.0, env("PITCH", 0.0));
    b.prime_frame();

    // Optionally accumulate first, as before orbiting again in the app.
    let settle: u32 = env("SETTLE", 0);
    for n in 1..=settle {
        trace(&b, 50_000 + n, jitter(n));
        let mean = accumulate(&b, n);
        denoise(
            &b,
            b.frame.color(),
            mean,
            if n > 1 { n } else { 0 },
            false,
            false,
            n == 1,
        );
    }

    // CHANGE=slice|hdri: the scene changes under a still camera instead.
    let change: String = env("CHANGE", String::new());
    if !change.is_empty() {
        scene_change(&mut b, &change, frames, references);
        return;
    }

    // Orbit: one sample per frame, reprojected.
    let every: u32 = env("EVERY", 0);
    let spp: u32 = env("SPP", 1);
    let mut traced = std::time::Duration::ZERO;
    let mut last = Vec::new();
    for i in 0..frames {
        b.controller.camera_mut().rotate(orbit, 0.0);
        b.controller.camera_mut().zoom(zoom);
        let start = std::time::Instant::now();
        let scene = trace_spp(&b, i, spp);
        traced += start.elapsed();
        denoise(&b, scene, scene, 0, false, false, i == 0 && settle == 0);
        last.push((
            export(&b, Some(scene), 1, "moving_raw"),
            export(&b, None, u32::MAX, "moving_denoised"),
        ));
        last.drain(..last.len().saturating_sub(2));
        if every > 0 && (i + 1) % every == 0 {
            export(&b, None, u32::MAX, &format!("orbit_{}", i + 1));
        }
    }
    println!(
        "trace: {:.1} ms/frame at {spp} spp",
        traced.as_secs_f64() * 1e3 / frames as f64
    );
    let [(previous_raw, previous_denoised), (moving_raw, moving_denoised)] =
        <[_; 2]>::try_from(last).expect("two frames");
    println!(
        "frame-to-frame: raw {:.2}, denoised {:.2}",
        rms(&previous_raw, &moving_raw),
        rms(&previous_denoised, &moving_denoised)
    );

    // Reference at the final pose.
    let mut reference = b.frame.color();
    for n in 1..=references {
        trace(&b, 100_000 + n, jitter(n));
        reference = accumulate(&b, n);
    }
    let reference = export(&b, Some(reference), u32::MAX, "reference");

    println!(
        "moving ({frames} frames at {orbit} rad, zoom {zoom}): raw {:.2}, denoised {:.2}",
        rms(&moving_raw, &reference),
        rms(&moving_denoised, &reference)
    );
    let width = b.frame.export().texture().width() as usize;
    println!(
        "streaks: raw {:.3}, denoised {:.3}",
        streaks(&moving_raw, &reference, width),
        streaks(&moving_denoised, &reference, width)
    );
    println!(
        "outliers (ppm): raw {:.0}, denoised {:.0}",
        outliers(&moving_raw, &reference),
        outliers(&moving_denoised, &reference)
    );
    println!(
        "detail: raw {:.2}, denoised {:.2}",
        detail(&moving_raw, &reference, width),
        detail(&moving_denoised, &reference, width)
    );

    // Holding still after the orbit: the feature becomes the running mean.
    println!("still\traw\tdenoised\tdetail raw\tdetail denoised");
    for n in 1..=env("STILL", 64) {
        trace(&b, 10_000 + n, jitter(n));
        let mean = accumulate(&b, n);
        denoise(
            &b,
            b.frame.color(),
            mean,
            if n > 1 { n } else { 0 },
            false,
            false,
            false,
        );
        if n.is_power_of_two() {
            let raw = export(&b, Some(mean), n, &format!("still_{n}_raw"));
            let denoised = export(&b, None, u32::MAX, &format!("still_{n}_denoised"));
            println!(
                "{n}\t{:.2}\t{:.2}\t{:.2}\t{:.2}",
                rms(&raw, &reference),
                rms(&denoised, &reference),
                detail(&raw, &reference, width),
                detail(&denoised, &reference, width)
            );
        }
    }

    // One sample from nothing.
    let scene = trace_spp(&b, 20_000, spp);
    denoise(&b, scene, scene, 0, true, true, true);
    let raw = export(&b, Some(scene), 1, "reset_raw");
    let denoised = export(&b, None, u32::MAX, "reset_denoised");
    println!(
        "reset 1 spp: raw {:.2}, denoised {:.2}",
        rms(&raw, &reference),
        rms(&denoised, &reference)
    );
}

/// After settling: `slice` sweeps a crop plane one step per frame (a slider
/// drag), `hdri` switches the environment once and then accumulates.
/// OLD=1 hides the change from the denoiser, as before it was told.
fn scene_change(b: &mut Bench, change: &str, frames: u32, references: u32) {
    let flag = env("OLD", 0) == 0;
    match change {
        "slice" => {
            let axis: usize = env("SLICE_AXIS", 2);
            let (start, step): (f32, f32) = (env("SLICE_START", 0.3), env("SLICE_STEP", 0.01));
            let mut last = Vec::new();
            for i in 0..frames {
                b.asset.crop.settings_mut().max[axis] = start - step * i as f32;
                b.asset.crop.update_settings(&b.gpu);
                b.relight();
                trace(b, i, Vec2::ZERO);
                denoise(b, b.frame.color(), b.frame.color(), 0, flag, flag, false);
                export(b, None, u32::MAX, &format!("slice_{i}"));
                last.push((
                    export(b, Some(b.frame.color()), 1, "moving_raw"),
                    export(b, None, u32::MAX, "moving_denoised"),
                ));
                last.drain(..last.len().saturating_sub(1));
            }
            let mut reference = b.frame.color();
            for n in 1..=references {
                trace(b, 100_000 + n, jitter(n));
                reference = accumulate(b, n);
            }
            let reference = export(b, Some(reference), u32::MAX, "reference");
            let (raw, denoised) = &last[0];
            println!(
                "slice ({frames} frames): raw {:.2}, denoised {:.2}; outliers (ppm) raw {:.0}, denoised {:.0}",
                rms(raw, &reference),
                rms(denoised, &reference),
                outliers(raw, &reference),
                outliers(denoised, &reference)
            );
        }
        "hdri" => {
            b.asset.hdri.index = env("HDRI_TO", 3);
            b.asset.update(&b.gpu, &mut b.controller);
            b.relight();
            let mut reference = b.frame.color();
            for n in 1..=references {
                trace(b, 100_000 + n, jitter(n));
                reference = accumulate(b, n);
            }
            let reference = export(b, Some(reference), u32::MAX, "reference");
            println!("after switch\traw\tdenoised");
            for n in 1..=frames {
                trace(b, 30_000 + n, jitter(n));
                let mean = accumulate(b, n);
                denoise(
                    b,
                    b.frame.color(),
                    mean,
                    if n > 1 { n } else { 0 },
                    flag && n == 1,
                    false,
                    false,
                );
                if n.is_power_of_two() {
                    let raw = export(b, Some(mean), n, &format!("hdri_{n}_raw"));
                    let denoised = export(b, None, u32::MAX, &format!("hdri_{n}_denoised"));
                    println!(
                        "{n}\t{:.2}\t{:.2}",
                        rms(&raw, &reference),
                        rms(&denoised, &reference)
                    );
                }
            }
        }
        "rotate" => {
            let step: f32 = env("ROTATE_STEP", 0.01);
            let mut last = Vec::new();
            for i in 0..frames {
                b.asset.hdri.settings_mut().rotation += step;
                b.asset.hdri.update_settings(&b.gpu);
                b.relight();
                trace(b, i, Vec2::ZERO);
                denoise(b, b.frame.color(), b.frame.color(), 0, flag, false, false);
                last.push((
                    export(b, Some(b.frame.color()), 1, "moving_raw"),
                    export(b, None, u32::MAX, "moving_denoised"),
                ));
                last.drain(..last.len().saturating_sub(1));
            }
            let mut reference = b.frame.color();
            for n in 1..=references {
                trace(b, 100_000 + n, jitter(n));
                reference = accumulate(b, n);
            }
            let reference = export(b, Some(reference), u32::MAX, "reference");
            let (raw, denoised) = &last[0];
            println!(
                "rotate ({frames} frames): raw {:.2}, denoised {:.2}; outliers (ppm) raw {:.0}, denoised {:.0}",
                rms(raw, &reference),
                rms(denoised, &reference),
                outliers(raw, &reference),
                outliers(denoised, &reference)
            );
        }
        _ => panic!("CHANGE is slice, hdri or rotate"),
    }
}
