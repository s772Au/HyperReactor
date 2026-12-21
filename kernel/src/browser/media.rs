//! CPU-only timeline encoders. The host uses a separate process so that
//! decoding and block matching cannot stall the kernel's admission thread.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use jpeg_encoder::{ColorType, Encoder};
use zune_jpeg::{JpegDecoder, zune_core::bytestream::ZCursor};

#[derive(Deserialize)]
struct Job {
    frames: Vec<String>,
    formats: Vec<String>,
    events: Vec<(String, i32, i32)>,
    quality: u8,
}
#[derive(Clone)]
struct Image {
    w: usize,
    h: usize,
    data: Vec<u8>,
}
type Color = [u8; 3];
impl Image {
    fn decode(raw: &str) -> Option<Self> {
        let bytes = STANDARD.decode(raw).ok()?;
        let mut d = JpegDecoder::new(ZCursor::new(bytes));
        d.decode_headers().ok()?;
        let i = d.info()?;
        let (w, h) = (i.width as usize, i.height as usize);
        if w * h > 2_073_600 || w == 0 || h == 0 {
            return None;
        }
        let data = d.decode().ok()?;
        (data.len() == 3 * w * h).then_some(Self { w, h, data })
    }
    fn encode(&self, q: u8) -> Option<String> {
        let mut data = vec![];
        Encoder::new(&mut data, q)
            .encode(&self.data, self.w as u16, self.h as u16, ColorType::Rgb)
            .ok()?;
        Some(STANDARD.encode(data))
    }
    fn put(&mut self, x: i32, y: i32, rgb: Color) {
        if x < 0 || y < 0 || x as usize >= self.w || y as usize >= self.h {
            return;
        }
        let i = (y as usize * self.w + x as usize) * 3;
        self.data[i..i + 3].copy_from_slice(&rgb);
    }
    fn line(&mut self, (x, y): (i32, i32), (u, v): (i32, i32), rgb: Color) {
        let n = (x - u).abs().max((y - v).abs()).max(1);
        for i in 0..=n {
            self.put(x + i * (u - x) / n, y + i * (v - y) / n, rgb)
        }
    }
    fn gray(&self) -> Vec<u8> {
        self.data
            .as_chunks::<3>()
            .0
            .iter()
            .map(|p| ((p[0] as u32 * 77 + p[1] as u32 * 150 + p[2] as u32 * 29) >> 8) as u8)
            .collect()
    }
    fn number(&mut self, x: i32, y: i32, n: usize) {
        let digits = [
            0x7b6f, 0x2492, 0x73e7, 0x73cf, 0x5bc9, 0x79cf, 0x79ef, 0x7249, 0x7bef, 0x7bcf,
        ];
        for (i, d) in n.to_string().bytes().enumerate() {
            for j in 0..10 {
                for k in 0..8 {
                    let on =
                        k < 6 && digits[(d - b'0') as usize] & (1 << (14 - j / 2 * 3 - k / 2)) != 0;
                    self.put(
                        x + i as i32 * 8 + k,
                        y + j,
                        if on { [255, 255, 0] } else { [0; 3] },
                    );
                }
            }
        }
    }
    fn flow(&mut self, old: &Self) {
        let prev = old.gray();
        let next = self.gray();
        let (w, h) = (self.w, self.h);
        // Sparse 9x9 block matches. Reject flat patches, repeated matches,
        // stationary features and large residuals.
        for y in (22..h.saturating_sub(22)).step_by(30) {
            for x in (22..w.saturating_sub(22)).step_by(30) {
                let cost = |dx: i32, dy: i32| {
                    let mut sad = 0;
                    for row in (y - 4..=y + 4).step_by(2) {
                        let i = row * w + x - 4;
                        let j = i
                            .checked_add_signed(dy as isize * w as isize + dx as isize)
                            .unwrap();
                        for p in (0..9).step_by(2) {
                            sad += prev[i + p].abs_diff(next[j + p]) as i32;
                        }
                    }
                    sad
                };
                let idle = cost(0, 0);
                if idle < 220 {
                    continue;
                }
                let mut best = (idle, 0, 0);
                let mut second = idle;
                for dy in -15..=15 {
                    for dx in -15..=15 {
                        let v = cost(dx, dy);
                        if v < best.0 {
                            second = best.0;
                            best = (v, dx, dy)
                        } else {
                            second = second.min(v)
                        }
                    }
                }
                let (v, dx, dy) = best;
                if v > 480 || v * 2 >= idle || second <= v + 24 || dx * dx + dy * dy < 4 {
                    continue;
                }
                let (x, y) = (x as i32, y as i32);
                let (a, b) = (x + dx, y + dy);
                let c = [255, 50, 10];
                self.line((x, y), (a, b), c);
                self.line((a, b), (a - (dx + dy) / 3, b - (dy - dx) / 3), c);
                self.line((a, b), (a - (dx - dy) / 3, b - (dy + dx) / 3), c);
                self.put(x, y, [0, 255, 255]);
            }
        }
    }
    fn changes(&mut self, frames: &[Self]) {
        for (n, pair) in frames.windows(2).enumerate() {
            let mut left = self.w;
            let mut top = self.h;
            let (mut right, mut bottom) = (0, 0);
            for (i, (a, b)) in pair[0]
                .data
                .as_chunks::<3>()
                .0
                .iter()
                .zip(pair[1].data.as_chunks::<3>().0)
                .enumerate()
            {
                if a.iter().zip(b).any(|(a, b)| a.abs_diff(*b) > 40) {
                    let (x, y) = (i % self.w, i / self.w);
                    left = left.min(x);
                    top = top.min(y);
                    right = right.max(x);
                    bottom = bottom.max(y);
                }
            }
            if left > right {
                continue;
            }
            let (l, t, r, b) = (left as i32, top as i32, right as i32, bottom as i32);
            let c = [[255, 80, 0], [255, 230, 0], [0, 255, 255]][n % 3];
            for y in [t, b] {
                self.line((l, y), (r, y), c)
            }
            for x in [l, r] {
                self.line((x, t), (x, b), c)
            }
            self.number(l, t, n + 1);
        }
    }
    fn glyphs(&mut self, events: &[(String, i32, i32)]) {
        let mut last = None;
        for (n, (kind, x, y)) in events.iter().enumerate() {
            let (x, y) = (*x, *y);
            if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
                continue;
            }
            if let Some(p) = last {
                self.line(p, (x, y), [255, 168, 0])
            }
            last = Some((x, y));
            for dy in -7..=7 {
                for dx in -7..=7 {
                    if kind == "fill" {
                        if dx == 0 || dy == 0 {
                            self.put(x + dx, y + dy, [0, 255, 255])
                        }
                    } else if (25..=49).contains(&(dx * dx + dy * dy)) {
                        self.put(x + dx, y + dy, [255, 0, 0])
                    }
                }
            }
            self.number(x + 7, y, n + 1);
        }
    }
}
fn render(kind: &str, frames: &[Image], events: &[(String, i32, i32)]) -> Option<Image> {
    let n = frames.len();
    let mut out = frames.last()?.clone();
    let (w, h) = (out.w, out.h);
    match kind {
        "flow" if n >= 2 => out.flow(&frames[n - 2]),
        "rgb" if n >= 3 => {
            for (ch, k) in [0, n / 2, n - 1].into_iter().enumerate() {
                for (dst, v) in out
                    .data
                    .iter_mut()
                    .skip(ch)
                    .step_by(3)
                    .zip(frames[k].gray())
                {
                    *dst = v
                }
            }
        }
        "rank" if n >= 2 => {
            let mut scores = vec![0i32; w * h * 3];
            let mut norm = 0;
            for (k, f) in frames.iter().enumerate() {
                let a = (k as i32) * 2 + 1 - n as i32;
                norm += a.abs();
                for (dst, v) in scores.iter_mut().zip(&f.data) {
                    *dst += a * i32::from(*v)
                }
            }
            for (dst, v) in out.data.iter_mut().zip(scores) {
                *dst = (128 + v * 2 / norm).clamp(0, 255) as u8
            }
        }
        "slit" if n >= 2 => {
            let mut pixels = Vec::with_capacity((w + 64) * h * 3);
            for y in 0..h {
                pixels.extend_from_slice(&out.data[y * w * 3..(y + 1) * w * 3]);
                let p = (y * w + w / 2) * 3;
                for x in 0..64 {
                    pixels.extend_from_slice(&frames[x * n / 64].data[p..p + 3])
                }
            }
            out.w += 64;
            out.data = pixels;
        }
        "boxes" if n >= 2 => out.changes(frames),
        "glyph" => out.glyphs(events),
        "trail" if n >= 2 => {
            out.data.clone_from(&frames[0].data);
            for f in &frames[1..] {
                for (dst, v) in out.data.iter_mut().zip(&f.data) {
                    *dst = ((u16::from(*dst) + u16::from(*v)) / 2) as u8
                }
            }
        }
        "grid" if n >= 4 => {
            for y in 0..h {
                for x in 0..w {
                    let k = (2 * y / h) * 2 + 2 * x / w;
                    let i = ((2 * y % h) * w + (2 * x % w)) * 3;
                    let j = (y * w + x) * 3;
                    out.data[j..j + 3].copy_from_slice(&frames[k * (n - 1) / 3].data[i..i + 3]);
                }
            }
        }
        _ => return None,
    }
    Some(out)
}
fn process(job: Job) -> Option<Value> {
    if job.frames.is_empty()
        || job.frames.len() > 64
        || job.formats.len() > 8
        || job.events.len() > 256
    {
        return None;
    }
    let mut images = vec![];
    let mut total = 0;
    for frame in &job.frames {
        let image = Image::decode(frame)?;
        total += image.data.len();
        if total > 192 * 1024 * 1024
            || images
                .first()
                .is_some_and(|im: &Image| (im.w, im.h) != (image.w, image.h))
        {
            return None;
        }
        images.push(image)
    }
    let mut output = serde_json::Map::new();
    for format in job.formats {
        if let Some(im) = render(&format, &images, &job.events) {
            output.insert(format, json!(im.encode(job.quality)?));
        }
    }
    Some(Value::Object(output))
}
pub fn serve() {
    for row in io::stdin().lock().lines().map_while(Result::ok) {
        let result = serde_json::from_str(&row).ok().and_then(process);
        send(json!({"images":result}));
    }
}
