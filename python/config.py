"""كل الإعدادات من متغيرات البيئة (أو ملف .env)."""
import os
from pathlib import Path
from zoneinfo import ZoneInfo

from dotenv import load_dotenv

load_dotenv()


def _str(name: str, default: str = "") -> str:
    return os.getenv(name, "").strip() or default


def _int(name: str, default: int) -> int:
    raw = _str(name, str(default))
    try:
        value = int(raw)
    except ValueError:
        raise SystemExit(f"{name} لازم يكون رقم، والقيمة الحالية: {raw!r}")
    if value < 1:
        raise SystemExit(f"{name} لازم يكون 1 أو أكتر")
    return value


BOT_TOKEN = _str("BOT_TOKEN")
MAX_CONCURRENT_IMAGES = _int("MAX_CONCURRENT_IMAGES", 3)
MAX_CONCURRENT_VIDEOS = _int("MAX_CONCURRENT_VIDEOS", 1)
MAX_ITEMS_PER_SESSION = _int("MAX_ITEMS_PER_SESSION", 50)
MAX_ZIP_FILES = _int("MAX_ZIP_FILES", 100)
MAX_ZIP_TOTAL_MB = _int("MAX_ZIP_TOTAL_MB", 500)
MAX_DIMENSION = _int("MAX_DIMENSION", 4096)
SEND_AS_PHOTO = _str("SEND_AS", "document").lower() == "photo"
SESSION_TIMEOUT_MIN = _int("SESSION_TIMEOUT_MIN", 15)
VIDEO_TIMEOUT_SEC = _int("VIDEO_TIMEOUT_SEC", 1800)
TIMEZONE = ZoneInfo(_str("TIMEZONE", "Asia/Damascus"))
MAX_REMINDERS_PER_USER = _int("MAX_REMINDERS_PER_USER", 50)
ALLOWED_IDS = {int(x) for x in _str("ALLOWED_IDS").replace(",", " ").split()}
DATA_DIR = Path(_str("DATA_DIR", "./data")).resolve()
MAX_DOWNLOAD_MB = _int("MAX_DOWNLOAD_MB", 20)
MAX_UPLOAD_MB = _int("MAX_UPLOAD_MB", 50)
BOT_API_URL = _str("BOT_API_URL")
BOT_API_LOCAL = _str("BOT_API_LOCAL", "0").lower() in {"1", "true", "yes"}
