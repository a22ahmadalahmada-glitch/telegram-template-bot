"""القالب (.ai) والصور والفيديو والضغط. كل الدوال هون عادية (sync) وبتشتغل بـ thread."""
import io
import json
import re
import subprocess
import threading
import zipfile
from dataclasses import dataclass
from pathlib import Path

from PIL import Image, ImageCms, ImageOps

import config

Image.MAX_IMAGE_PIXELS = None  # منفحص الحجم بإيدنا تحت
MAX_PIXELS = 100_000_000
Size = tuple[int, int]

PRESETS: dict[str, Size] = {
    "post": (1080, 1080), "square": (1080, 1080), "بوست": (1080, 1080), "مربع": (1080, 1080),
    "portrait": (1080, 1350), "طولي": (1080, 1350),
    "story": (1080, 1920), "reel": (1080, 1920), "ستوري": (1080, 1920), "ريل": (1080, 1920),
    "landscape": (1920, 1080), "عرضي": (1920, 1080),
}
ARABIC_DIGITS = str.maketrans("٠١٢٣٤٥٦٧٨٩", "0123456789")


class UserError(Exception):
    """خطأ نصّه بينعرض للمستخدم متل ما هو."""


# ---------- خيارات الأمر ----------
@dataclass(frozen=True)
class Options:
    size: Size | None = None
    original: bool = False   # نفس قياس الصورة الأصلية
    contain: bool = False    # الصورة كاملة بدون قص (مع خلفية بيضا)
    stretch: bool = False    # مط القالب ليعبّي القياس
    page: int | None = None  # رقم الآرتبورد


def parse_options(text: str) -> Options:
    opts: dict = {}
    for token in text.translate(ARABIC_DIGITS).lower().split():
        if m := re.fullmatch(r"(\d{1,5})[x×*](\d{1,5})", token):
            size = (int(m[1]), int(m[2]))
            if min(size) < 16 or max(size) > config.MAX_DIMENSION:
                raise UserError(f"القياس لازم يكون بين 16 و {config.MAX_DIMENSION} بكسل.")
            opts["size"] = size
        elif token in PRESETS:
            opts["size"] = PRESETS[token]
        elif token in ("original", "اصلي", "أصلي"):
            opts["original"] = True
        elif token in ("fit", "كامل"):
            opts["contain"] = True
        elif token in ("stretch", "مط"):
            opts["stretch"] = True
        elif m := re.fullmatch(r"p(\d{1,3})", token):
            opts["page"] = int(m[1])
        else:
            raise UserError(
                f"ما فهمت «{token[:40]}».\nأمثلة: 1080x1350 أو post / portrait / story / landscape "
                "أو original، ومعها fit أو stretch أو p2"
            )
    return Options(**opts)


# ---------- القالب ----------
def _run(args: list, timeout: int) -> bytes:
    try:
        done = subprocess.run([str(a) for a in args], capture_output=True, timeout=timeout,
                              stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        raise UserError("المعالجة أخدت وقت أكتر من المسموح ووقفت.")
    if done.returncode != 0:
        tail = done.stderr.decode(errors="replace")[-800:]
        raise RuntimeError(f"{args[0]} failed ({done.returncode}): {tail}")
    return done.stdout


@dataclass
class Template:
    path: Path
    name: str
    pages: list[tuple[float, float]]  # قياس كل آرتبورد بالنقاط (1pt = 1px بإليستريتور)

    def pick_page(self, opts: Options, target: Size | None) -> int:
        """إذا انطلب قياس، منختار الآرتبورد الأقرب إلو بالنسبة."""
        if opts.page is not None:
            if not 1 <= opts.page <= len(self.pages):
                raise UserError(f"القالب فيه {len(self.pages)} آرتبورد بس.")
            return opts.page
        if target is None:
            return 1
        ratio = target[0] / target[1]

        def distance(i: int) -> float:
            w, h = self.pages[i]
            r = w / h
            return max(r / ratio, ratio / r)

        return min(range(len(self.pages)), key=distance) + 1


def load_template(path: Path, name: str) -> tuple[Template, bool]:
    """بيفحص الملف وبيرجّع القالب، وإذا القالب مصمت (ما فيه شفافية)."""
    with path.open("rb") as f:
        if b"%PDF-" not in f.read(1024):
            raise UserError(
                "هالملف مو متوافق مع PDF. من إليستريتور: Save As ← Adobe Illustrator (.ai) "
                "وفعّل «Create PDF Compatible File» وارجع ابعته."
            )
    try:
        first = _run(["pdftotext", "-l", 1, path, "-"], 60)
        if b"saved without PDF Content" in b" ".join(first.split()):
            raise UserError(
                "الملف محفوظ بدون محتوى PDF. احفظه من جديد وفعّل خيار «Create PDF Compatible File»."
            )
        info = _run(["pdfinfo", "-box", "-f", 1, "-l", 50, path], 60).decode(errors="replace")
    except RuntimeError:
        raise UserError("ما قدرت افتح الملف، يمكن خربان أو محمي بكلمة سر.")
    pages = []
    for m in re.finditer(r"^Page\s+\d+ CropBox:\s+(\S+)\s+(\S+)\s+(\S+)\s+(\S+)", info, re.M):
        x0, y0, x1, y1 = map(float, m.groups())
        pages.append((abs(x1 - x0), abs(y1 - y0)))
    if not pages or any(min(p) <= 0 for p in pages):
        raise UserError("ما لقيت آرتبورد صالح بالملف.")
    template = Template(path, name, pages)
    preview, _ = render_template(template, 1, template_canvas(template, 1), False)
    with Image.open(preview) as im:
        opaque = im.convert("RGBA").getchannel("A").getextrema()[0] == 255
    return template, opaque


def template_canvas(t: Template, page: int) -> Size:
    """القياس الافتراضي: قياس القالب، وأصغر ضلع 1080 على الأقل."""
    w, h = t.pages[page - 1]
    scale = max(1.0, 1080 / min(w, h))
    return _cap((w * scale, h * scale))


def _cap(size: tuple[float, float]) -> Size:
    scale = min(1.0, config.MAX_DIMENSION / max(size))
    return max(1, round(size[0] * scale)), max(1, round(size[1] * scale))


_render_lock = threading.Lock()


def render_template(t: Template, page: int, canvas: Size, stretch: bool) -> tuple[Path, bool]:
    """بيرسم القالب PNG شفاف. بيرجّع المسار، وإذا نسبة القالب مختلفة عن القياس."""
    pw, ph = t.pages[page - 1]
    scale = min(canvas[0] / pw, canvas[1] / ph)
    w, h = max(1, round(pw * scale)), max(1, round(ph * scale))
    mismatch = w / canvas[0] < 0.98 or h / canvas[1] < 0.98
    if stretch or not mismatch:
        w, h = canvas
    out = t.path.parent / f"{t.path.stem}_{page}_{w}x{h}.png"
    with _render_lock:
        if not out.exists():
            tmp = out.with_name(out.stem + "_tmp")
            _run(["pdftocairo", "-png", "-transp", "-cropbox", "-singlefile", "-f", page, "-l", page,
                  "-scale-to-x", w, "-scale-to-y", h, t.path, tmp], 120)
            tmp.with_name(tmp.name + ".png").replace(out)
    return out, mismatch


def plan(t: Template, opts: Options, source: Size) -> tuple[Size, int]:
    """القياس النهائي + رقم الآرتبورد."""
    if opts.size:
        return opts.size, t.pick_page(opts, opts.size)
    if opts.original:
        return _cap(source), t.pick_page(opts, source)
    page = t.pick_page(opts, None)
    return template_canvas(t, page), page


# ---------- الصور ----------
def _to_srgb(im: Image.Image) -> Image.Image:
    icc = im.info.get("icc_profile")
    if icc and im.mode in ("RGB", "CMYK", "L"):
        try:
            return ImageCms.profileToProfile(
                im, ImageCms.ImageCmsProfile(io.BytesIO(icc)), ImageCms.createProfile("sRGB"),
                outputMode="RGB")
        except (ImageCms.PyCMSError, OSError):
            pass
    return im


def process_image(src: Path, dst: Path, t: Template, opts: Options) -> bool:
    """بيركّب القالب عالصورة وبيحفظ JPG. بيرجّع True إذا نسبة القالب مختلفة."""
    try:
        with Image.open(src) as im:
            if im.width * im.height > MAX_PIXELS:
                raise UserError("الصورة كبيرة كتير (أكتر من 100 ميغابكسل).")
            photo = _to_srgb(ImageOps.exif_transpose(im)).convert("RGBA")
    except UserError:
        raise
    except Exception:
        raise UserError("ما قدرت اقرا هالصورة. ابعتها JPG أو PNG أو WebP.")
    canvas, page = plan(t, opts, photo.size)
    overlay_path, mismatch = render_template(t, page, canvas, opts.stretch)
    resize = ImageOps.contain if opts.contain else ImageOps.fit
    photo = resize(photo, canvas, Image.Resampling.LANCZOS)
    result = Image.new("RGBA", canvas, "white")
    result.alpha_composite(photo, ((canvas[0] - photo.width) // 2, (canvas[1] - photo.height) // 2))
    with Image.open(overlay_path) as ov:
        ov = ov.convert("RGBA")
        result.alpha_composite(ov, ((canvas[0] - ov.width) // 2, (canvas[1] - ov.height) // 2))
    result.convert("RGB").save(dst, "JPEG", quality=95, subsampling=0)
    return mismatch and not opts.stretch


# ---------- الفيديو ----------
def _probe(src: Path) -> Size:
    try:
        data = json.loads(_run(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_streams",
                                "-of", "json", src], 60))
        s = data["streams"][0]
        w, h = int(s["width"]), int(s["height"])
    except (RuntimeError, LookupError, ValueError):
        raise UserError("ما قدرت اقرا هالفيديو.")
    rotation = next((abs(int(d["rotation"])) for d in s.get("side_data_list", []) if "rotation" in d), 0)
    return (h, w) if rotation % 180 == 90 else (w, h)


def process_video(src: Path, dst: Path, t: Template, opts: Options) -> tuple[Size, bool]:
    canvas, page = plan(t, opts, _probe(src))
    w, h = (max(2, d - d % 2) for d in canvas)  # H.264 بدو أرقام زوجية
    overlay_path, mismatch = render_template(t, page, (w, h), opts.stretch)
    if opts.contain:
        place = (f"scale={w}:{h}:force_original_aspect_ratio=decrease:flags=lanczos,"
                 f"pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:white")
    else:
        place = f"scale={w}:{h}:force_original_aspect_ratio=increase:flags=lanczos,crop={w}:{h}"
    graph = (f"[0:v:0]scale=trunc(iw*sar/2)*2:ih,setsar=1,{place},setsar=1[bg];"
             "[bg][1:v]overlay=(W-w)/2:(H-h)/2:format=auto,format=yuv420p[v]")
    _run(["ffmpeg", "-y", "-v", "error", "-i", src, "-i", overlay_path, "-filter_complex", graph,
          "-map", "[v]", "-map", "0:a:0?", "-c:v", "libx264", "-preset", "veryfast", "-crf", "20",
          "-c:a", "aac", "-b:a", "160k", "-movflags", "+faststart", dst], config.VIDEO_TIMEOUT_SEC)
    return (w, h), mismatch and not opts.stretch


# ---------- الضغط ----------
def safe_name(name: str, fallback: str) -> str:
    name = re.sub(r'[\x00-\x1f\x7f<>:"/\\|?*]', "_", name).strip(" .")
    if len(name) > 100:
        stem, dot, ext = name.rpartition(".")
        name = f"{stem[:90]}.{ext}" if dot and len(ext) < 9 else name[:100]
    return name or fallback


def build_zips(files: list[tuple[Path, str]], out_dir: Path, base: str) -> list[Path]:
    """بيضغط الملفات. إذا المجموع أكبر من حد الرفع بيقسمها على أكتر من zip مستقل."""
    limit = config.MAX_UPLOAD_MB * 1024 * 1024 * 95 // 100
    groups: list[list[tuple[Path, str]]] = []
    total = 0
    used: set[str] = set()
    for path, name in files:
        stem, dot, ext = name.rpartition(".")
        if not dot:
            stem, ext = name, ""
        unique, n = name, 1
        while unique.lower() in used:
            n += 1
            unique = f"{stem} ({n}){dot}{ext}"
        used.add(unique.lower())
        size = path.stat().st_size
        if not groups or total + size > limit:
            groups.append([])
            total = 0
        groups[-1].append((path, unique))
        total += size
    result = []
    for i, group in enumerate(groups, 1):
        out = out_dir / (f"{base}.zip" if len(groups) == 1 else f"{base}_{i}.zip")
        with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=6) as z:
            for path, name in group:
                z.write(path, name)
        result.append(out)
    return result
