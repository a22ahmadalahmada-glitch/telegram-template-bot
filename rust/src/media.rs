//! القالب (.ai) والصور والفيديو والضغط.
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::LazyLock,
    time::Duration,
};

use image::{codecs::jpeg::JpegEncoder, imageops, DynamicImage, ImageDecoder, ImageReader, Rgba, RgbaImage};
use regex::Regex;
use tokio::{process::Command, sync::Mutex};

use crate::{
    config::CONFIG,
    error::{user, Error, Result},
};

const MAX_PIXELS: u64 = 100_000_000;
pub type Size = (u32, u32);

fn preset(name: &str) -> Option<Size> {
    Some(match name {
        "post" | "square" | "بوست" | "مربع" => (1080, 1080),
        "portrait" | "طولي" => (1080, 1350),
        "story" | "reel" | "ستوري" | "ريل" => (1080, 1920),
        "landscape" | "عرضي" => (1920, 1080),
        _ => return None,
    })
}

/// بيحوّل الأرقام العربية (٠-٩) لأرقام عادية.
pub fn latin_digits(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '٠'..='٩' => char::from(b'0' + (c as u32 - '٠' as u32) as u8),
            _ => c,
        })
        .collect()
}

// ---------- خيارات الأمر ----------
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    pub size: Option<Size>,
    /// نفس قياس الصورة الأصلية
    pub original: bool,
    /// الصورة كاملة بدون قص (مع خلفية بيضا)
    pub contain: bool,
    /// مط القالب ليعبّي القياس
    pub stretch: bool,
    /// رقم الآرتبورد
    pub page: Option<usize>,
}

impl Options {
    pub fn parse(text: &str) -> Result<Self> {
        static SIZE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([0-9]{1,5})[x×*]([0-9]{1,5})$").unwrap());
        static PAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^p([0-9]{1,3})$").unwrap());
        let mut opts = Self::default();
        for token in latin_digits(text).to_lowercase().split_whitespace() {
            if let Some(m) = SIZE.captures(token) {
                let size: Size = (m[1].parse()?, m[2].parse()?);
                let max = CONFIG.max_dimension;
                if size.0.min(size.1) < 16 || size.0.max(size.1) > max {
                    return user(format!("القياس لازم يكون بين 16 و {max} بكسل."));
                }
                opts.size = Some(size);
            } else if let Some(size) = preset(token) {
                opts.size = Some(size);
            } else if let Some(m) = PAGE.captures(token) {
                opts.page = Some(m[1].parse()?);
            } else {
                match token {
                    "original" | "اصلي" | "أصلي" => opts.original = true,
                    "fit" | "كامل" => opts.contain = true,
                    "stretch" | "مط" => opts.stretch = true,
                    _ => {
                        let token: String = token.chars().take(40).collect();
                        return user(format!(
                            "ما فهمت «{token}».\nأمثلة: 1080x1350 أو post / portrait / story / landscape \
                             أو original، ومعها fit أو stretch أو p2"
                        ));
                    }
                }
            }
        }
        Ok(opts)
    }
}

// ---------- القالب ----------
async fn run<S: AsRef<OsStr>>(program: &str, args: impl IntoIterator<Item = S>, timeout: u64) -> Result<Vec<u8>> {
    let child = Command::new(program).args(args).stdin(Stdio::null()).kill_on_drop(true).output();
    let Ok(out) = tokio::time::timeout(Duration::from_secs(timeout), child).await else {
        return user("المعالجة أخدت وقت أكتر من المسموح ووقفت.");
    };
    let out = out?;
    if !out.status.success() {
        return Err(Error::Other(format!("{program} failed: {}", String::from_utf8_lossy(&out.stderr))));
    }
    Ok(out.stdout)
}

/// لتجميع وسائط من أنواع مختلفة (نصوص، أرقام، مسارات).
macro_rules! args {
    ($($a:expr),* $(,)?) => { [$(std::ffi::OsString::from($a)),*] };
}

#[derive(Clone, Debug)]
pub struct Template {
    pub path: PathBuf,
    pub name: String,
    /// قياس كل آرتبورد بالنقاط (1pt = 1px بإليستريتور)
    pub pages: Vec<(f64, f64)>,
}

fn cap((w, h): (f64, f64)) -> Size {
    let scale = (f64::from(CONFIG.max_dimension) / w.max(h)).min(1.0);
    (((w * scale).round() as u32).max(1), ((h * scale).round() as u32).max(1))
}

impl Template {
    /// بيفحص الملف وبيرجّع القالب، وإذا القالب مصمت (ما فيه شفافية).
    pub async fn load(path: PathBuf, name: String) -> Result<(Self, bool)> {
        let head = {
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::new();
            tokio::fs::File::open(&path).await?.take(1024).read_to_end(&mut buf).await?;
            buf
        };
        if !head.windows(5).any(|w| w == b"%PDF-") {
            return user(
                "هالملف مو متوافق مع PDF. من إليستريتور: Save As ← Adobe Illustrator (.ai) \
                 وفعّل «Create PDF Compatible File» وارجع ابعته.",
            );
        }
        let unreadable = |e| match e {
            Error::Other(e) => {
                log::warn!("template: {e}");
                Error::User("ما قدرت افتح الملف، يمكن خربان أو محمي بكلمة سر.".into())
            }
            e => e,
        };
        let first = run("pdftotext", args!["-l", "1", &path, "-"], 60).await.map_err(unreadable)?;
        let first = String::from_utf8_lossy(&first).split_whitespace().collect::<Vec<_>>().join(" ");
        if first.contains("saved without PDF Content") {
            return user("الملف محفوظ بدون محتوى PDF. احفظه من جديد وفعّل خيار «Create PDF Compatible File».");
        }
        let info = run("pdfinfo", args!["-box", "-f", "1", "-l", "50", &path], 60).await.map_err(unreadable)?;
        static CROP: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?m)^Page\s+\d+ CropBox:\s+(\S+)\s+(\S+)\s+(\S+)\s+(\S+)").unwrap());
        let mut pages = Vec::new();
        for m in CROP.captures_iter(&String::from_utf8_lossy(&info)) {
            let n = |i: usize| m[i].parse::<f64>();
            pages.push(((n(3)? - n(1)?).abs(), (n(4)? - n(2)?).abs()));
        }
        if pages.is_empty() || pages.iter().any(|p| p.0.min(p.1) <= 0.0) {
            return user("ما لقيت آرتبورد صالح بالملف.");
        }
        let t = Self { path, name, pages };
        let (preview, _) = t.render(1, t.canvas(1), false).await?;
        let opaque = tokio::task::spawn_blocking(move || -> Result<bool> {
            Ok(image::open(preview)?.to_rgba8().pixels().all(|p| p[3] == 255))
        })
        .await??;
        Ok((t, opaque))
    }

    /// القياس الافتراضي: قياس القالب، وأصغر ضلع 1080 على الأقل.
    fn canvas(&self, page: usize) -> Size {
        let (w, h) = self.pages[page - 1];
        let scale = (1080.0 / w.min(h)).max(1.0);
        cap((w * scale, h * scale))
    }

    /// إذا انطلب قياس، منختار الآرتبورد الأقرب إلو بالنسبة.
    fn pick_page(&self, opts: &Options, target: Option<Size>) -> Result<usize> {
        if let Some(page) = opts.page {
            if !(1..=self.pages.len()).contains(&page) {
                return user(format!("القالب فيه {} آرتبورد بس.", self.pages.len()));
            }
            return Ok(page);
        }
        let Some((w, h)) = target else { return Ok(1) };
        let ratio = f64::from(w) / f64::from(h);
        let distance = |(w, h): (f64, f64)| (w / h / ratio).max(ratio / (w / h));
        let best = (0..self.pages.len()).min_by(|&a, &b| distance(self.pages[a]).total_cmp(&distance(self.pages[b])));
        Ok(best.unwrap_or(0) + 1)
    }

    /// القياس النهائي + رقم الآرتبورد.
    fn plan(&self, opts: &Options, source: Size) -> Result<(Size, usize)> {
        if let Some(size) = opts.size {
            return Ok((size, self.pick_page(opts, Some(size))?));
        }
        if opts.original {
            return Ok((cap((source.0.into(), source.1.into())), self.pick_page(opts, Some(source))?));
        }
        let page = self.pick_page(opts, None)?;
        Ok((self.canvas(page), page))
    }

    /// بيرسم القالب PNG شفاف. بيرجّع المسار، وإذا نسبة القالب مختلفة عن القياس.
    async fn render(&self, page: usize, canvas: Size, stretch: bool) -> Result<(PathBuf, bool)> {
        static LOCK: Mutex<()> = Mutex::const_new(());
        let (pw, ph) = self.pages[page - 1];
        let (cw, ch) = (f64::from(canvas.0), f64::from(canvas.1));
        let scale = (cw / pw).min(ch / ph);
        let (mut w, mut h) = (((pw * scale).round() as u32).max(1), ((ph * scale).round() as u32).max(1));
        let mismatch = f64::from(w) / cw < 0.98 || f64::from(h) / ch < 0.98;
        if stretch || !mismatch {
            (w, h) = canvas;
        }
        let dir = self.path.parent().unwrap_or(Path::new("."));
        let stem = self.path.file_stem().unwrap_or_default().to_string_lossy();
        let out = dir.join(format!("{stem}_{page}_{w}x{h}.png"));
        let _guard = LOCK.lock().await;
        if !out.exists() {
            let tmp = dir.join(format!("{stem}_tmp"));
            let (page, w, h) = (page.to_string(), w.to_string(), h.to_string());
            let args = args![
                "-png", "-transp", "-cropbox", "-singlefile", "-f", &page, "-l", &page, "-scale-to-x", w,
                "-scale-to-y", h, &self.path, &tmp,
            ];
            run("pdftocairo", args, 120).await?;
            fs::rename(dir.join(format!("{stem}_tmp.png")), &out)?;
        }
        Ok((out, mismatch))
    }
}

// ---------- الصور ----------
fn read_photo(src: &Path) -> Result<DynamicImage> {
    let decode = || -> Result<DynamicImage> {
        let mut decoder = ImageReader::open(src)?.with_guessed_format()?.into_decoder()?;
        let (w, h) = decoder.dimensions();
        if u64::from(w) * u64::from(h) > MAX_PIXELS {
            return user("الصورة كبيرة كتير (أكتر من 100 ميغابكسل).");
        }
        let orientation = decoder.orientation()?;
        let mut im = DynamicImage::from_decoder(decoder)?;
        im.apply_orientation(orientation);
        Ok(DynamicImage::ImageRgba8(im.into_rgba8()))
    };
    decode().map_err(|e| match e {
        Error::Other(e) => {
            log::info!("unreadable image: {e}");
            Error::User("ما قدرت اقرا هالصورة. ابعتها JPG أو PNG أو WebP.".into())
        }
        e => e,
    })
}

/// بيركّب القالب عالصورة وبيحفظ JPG. بيرجّع true إذا نسبة القالب مختلفة.
pub async fn process_image(src: PathBuf, dst: PathBuf, t: &Template, opts: &Options) -> Result<bool> {
    let photo = tokio::task::spawn_blocking(move || read_photo(&src)).await??;
    let (canvas, page) = t.plan(opts, (photo.width(), photo.height()))?;
    let (overlay, mismatch) = t.render(page, canvas, opts.stretch).await?;
    let contain = opts.contain;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let (w, h) = canvas;
        let filter = imageops::FilterType::Lanczos3;
        let photo = if contain { photo.resize(w, h, filter) } else { photo.resize_to_fill(w, h, filter) };
        let mut result = RgbaImage::from_pixel(w, h, Rgba([255; 4]));
        for layer in [photo.into_rgba8(), image::open(overlay)?.into_rgba8()] {
            let x = (i64::from(w) - i64::from(layer.width())) / 2;
            let y = (i64::from(h) - i64::from(layer.height())) / 2;
            imageops::overlay(&mut result, &layer, x, y);
        }
        let rgb = DynamicImage::ImageRgba8(result).into_rgb8();
        let mut file = std::io::BufWriter::new(fs::File::create(dst)?);
        JpegEncoder::new_with_quality(&mut file, 95).encode_image(&rgb)?;
        std::io::Write::flush(&mut file)?;
        Ok(())
    })
    .await??;
    Ok(mismatch && !opts.stretch)
}

// ---------- الفيديو ----------
async fn probe(src: &Path) -> Result<Size> {
    let args = args!["-v", "error", "-select_streams", "v:0", "-show_streams", "-of", "json", src];
    let read = async {
        let data: serde_json::Value = serde_json::from_slice(&run("ffprobe", args, 60).await.ok()?).ok()?;
        let s = &data["streams"][0];
        let (w, h) = (s["width"].as_u64()? as u32, s["height"].as_u64()? as u32);
        let rotation = s["side_data_list"]
            .as_array()
            .and_then(|l| l.iter().find_map(|d| d["rotation"].as_f64()))
            .unwrap_or(0.0);
        Some(if (rotation.abs() as u32) % 180 == 90 { (h, w) } else { (w, h) })
    };
    match read.await {
        Some(size) => Ok(size),
        None => user("ما قدرت اقرا هالفيديو."),
    }
}

pub async fn process_video(src: &Path, dst: &Path, t: &Template, opts: &Options) -> Result<(Size, bool)> {
    let (canvas, page) = t.plan(opts, probe(src).await?)?;
    let even = |d: u32| (d - d % 2).max(2); // H.264 بدو أرقام زوجية
    let (w, h) = (even(canvas.0), even(canvas.1));
    let (overlay, mismatch) = t.render(page, (w, h), opts.stretch).await?;
    let place = if opts.contain {
        format!(
            "scale={w}:{h}:force_original_aspect_ratio=decrease:flags=lanczos,\
             pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:white"
        )
    } else {
        format!("scale={w}:{h}:force_original_aspect_ratio=increase:flags=lanczos,crop={w}:{h}")
    };
    let graph = format!(
        "[0:v:0]scale=trunc(iw*sar/2)*2:ih,setsar=1,{place},setsar=1[bg];\
         [bg][1:v]overlay=(W-w)/2:(H-h)/2:format=auto,format=yuv420p[v]"
    );
    let args = args![
        "-y", "-v", "error", "-i", src, "-i", overlay, "-filter_complex", graph, "-map", "[v]", "-map", "0:a:0?",
        "-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-c:a", "aac", "-b:a", "160k", "-movflags",
        "+faststart", dst,
    ];
    run("ffmpeg", args, CONFIG.video_timeout_sec).await?;
    Ok(((w, h), mismatch && !opts.stretch))
}

// ---------- الضغط ----------
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) => name.split_at(i), // الامتداد مع النقطة
        None => (name, ""),
    }
}

pub fn safe_name(name: &str, fallback: &str) -> String {
    let clean: String =
        name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    let clean = clean.trim_matches([' ', '.']);
    let take = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    let result = if clean.chars().count() > 100 {
        match split_ext(clean) {
            (stem, ext) if !ext.is_empty() && ext.chars().count() < 10 => take(stem, 90) + ext,
            _ => take(clean, 100),
        }
    } else {
        clean.to_owned()
    };
    if result.is_empty() { fallback.to_owned() } else { result }
}

/// بيضغط الملفات. إذا المجموع أكبر من حد الرفع بيقسمها على أكتر من zip مستقل.
pub fn build_zips(files: &[(PathBuf, String)], out_dir: &Path, base: &str) -> Result<Vec<PathBuf>> {
    let limit = CONFIG.max_upload_mb * 1024 * 1024 * 95 / 100;
    let mut groups: Vec<Vec<(&PathBuf, String)>> = Vec::new();
    let mut total = 0;
    let mut used = HashSet::new();
    for (path, name) in files {
        let (stem, ext) = split_ext(name);
        let (mut unique, mut n) = (name.clone(), 1);
        while !used.insert(unique.to_lowercase()) {
            n += 1;
            unique = format!("{stem} ({n}){ext}");
        }
        let size = fs::metadata(path)?.len();
        if groups.is_empty() || total + size > limit {
            groups.push(Vec::new());
            total = 0;
        }
        groups.last_mut().expect("just pushed").push((path, unique));
        total += size;
    }
    let many = groups.len() > 1;
    let mut result = Vec::new();
    for (i, group) in groups.into_iter().enumerate() {
        let out = out_dir.join(if many { format!("{base}_{}.zip", i + 1) } else { format!("{base}.zip") });
        let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(fs::File::create(&out)?));
        for (path, name) in group {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .large_file(fs::metadata(path)?.len() >= u64::from(u32::MAX));
            zip.start_file(name, options)?;
            std::io::copy(&mut fs::File::open(path)?, &mut zip)?;
        }
        std::io::Write::flush(&mut zip.finish()?)?;
        result.push(out);
    }
    Ok(result)
}
