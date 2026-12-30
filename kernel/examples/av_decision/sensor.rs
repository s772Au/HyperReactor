//! The judge creates hold-outs independently of the Python training generator.

use base64::{Engine, engine::general_purpose::STANDARD};
use hyperreactor_kernel::{
    host::assembly::{PreparedBlock, PreparedImage, PreparedSample, capture_feed_key},
    media::audio::CapturedAudio,
};

pub const STEP_US: u64 = 20_000;
const WIDTH: u32 = 32;
const HEIGHT: u32 = 16;

fn picture(x: i32, index: usize) -> String {
    let mut pixels = Vec::new();
    let y = (3 + 3 * index % 10) as i32;
    for row in 0..HEIGHT as i32 {
        for col in 0..WIDTH as i32 {
            let intensity = if (col - x).abs() <= 1 && (row - y).abs() <= 1 {
                239
            } else if (col - (30 - x)).abs() <= 1 && (row - 4).abs() <= 1 {
                78
            } else {
                ((3 * row + 5 * col) % 17) as u8
            };
            pixels.push(intensity);
        }
    }
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, WIDTH, HEIGHT);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&pixels)
        .unwrap();
    format!("data:image/png;base64,{}", STANDARD.encode(bytes))
}

/// Each tuple is one horizontal position and one cue in Hz. A zero cue is silent.
pub fn window(samples: &[(i32, u32)], generation: u64, start_us: u64) -> [PreparedBlock; 2] {
    let mut images = Vec::new();
    let mut pcm = Vec::new();
    for (i, &(x, hz)) in samples.iter().enumerate() {
        images.push(PreparedImage {
            url: picture(x, i),
            width: WIDTH,
            height: HEIGHT,
            pinned: false,
            captured_us: start_us + i as u64 * STEP_US,
            annotations: Vec::new(),
        });
        for j in 0..320 {
            let phase = std::f32::consts::TAU * hz as f32 * j as f32 / 16_000.0;
            pcm.push((12_000.0 * phase.sin()) as i16);
        }
    }
    let clip = CapturedAudio::from_pcm16(16_000, 1, pcm).unwrap();
    [
        PreparedBlock {
            feed: capture_feed_key(11),
            generation,
            prepared_us: start_us,
            sample: PreparedSample::Images(images),
        },
        clip.prepared_block(1, generation, start_us),
    ]
}
