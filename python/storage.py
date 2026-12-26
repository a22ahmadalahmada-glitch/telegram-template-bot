"""التخزين (SQLite) وفهم مواعيد التذكير."""
import calendar
import json
import re
import sqlite3
from dataclasses import dataclass
from datetime import date, datetime, time, timedelta, timezone
from pathlib import Path

import config
from media import ARABIC_DIGITS, Template, UserError

REPEAT = {
    "daily": "daily", "يومي": "daily", "يوميا": "daily", "يومياً": "daily",
    "weekly": "weekly", "اسبوعي": "weekly", "أسبوعي": "weekly",
    "monthly": "monthly", "شهري": "monthly",
}
REPEAT_LABEL = {"": "", "daily": " (كل يوم)", "weekly": " (كل أسبوع)", "monthly": " (كل شهر)"}
WEEKDAYS = {  # الاتنين = 0
    "mon": 0, "monday": 0, "الاتنين": 0, "الاثنين": 0, "الإثنين": 0,
    "tue": 1, "tuesday": 1, "التلاتا": 1, "الثلاثاء": 1,
    "wed": 2, "wednesday": 2, "الاربعا": 2, "الأربعاء": 2, "الاربعاء": 2,
    "thu": 3, "thursday": 3, "الخميس": 3,
    "fri": 4, "friday": 4, "الجمعة": 4, "الجمعه": 4,
    "sat": 5, "saturday": 5, "السبت": 5,
    "sun": 6, "sunday": 6, "الاحد": 6, "الأحد": 6,
}
UNITS = {"s": 1, "m": 60, "د": 60, "h": 3600, "س": 3600, "d": 86400, "ي": 86400, "w": 604800}
REMIND_HELP = (
    "طريقة التذكير:\n"
    "/remind 10m اشرب مي\n"
    "/remind 2h30m اتصل بالعميل\n"
    "/remind 18:00 اجتماع\n"
    "/remind بكرا 09:30 تسليم التصميم\n"
    "/remind 2027-01-15 10:00 تجديد العقد\n"
    "/remind daily 09:00 انشر الستوري\n"
    "/remind weekly الأحد 10:00 تقرير الأسبوع\n"
    "/remind monthly 01/02/2027 12:00 الفواتير\n\n"
    "أو رد على أي رسالة بـ /remind 1h لذكّرك فيها.\n"
    "الوحدات: m دقيقة، h ساعة، d يوم، w أسبوع."
)


@dataclass
class When:
    due: datetime
    repeat: str
    text: str


def _parse_date(token: str, today: date) -> date | None:
    if m := re.fullmatch(r"(\d{4})-(\d{1,2})-(\d{1,2})", token):
        y, mo, d = map(int, m.groups())
    elif m := re.fullmatch(r"(\d{1,2})/(\d{1,2})(?:/(\d{4}))?", token):
        d, mo, y = int(m[1]), int(m[2]), int(m[3] or today.year)
    else:
        return None
    try:
        return date(y, mo, d)
    except ValueError:
        raise UserError(f"التاريخ {token} مو صحيح.")


def parse_when(args: str, now: datetime) -> When:
    """now لازم يكون بالمنطقة الزمنية المحلية."""
    rest = args.strip()

    def peek() -> str:
        return rest.split(maxsplit=1)[0].translate(ARABIC_DIGITS).lower() if rest else ""

    def advance() -> None:
        nonlocal rest
        parts = rest.split(maxsplit=1)
        rest = parts[1] if len(parts) > 1 else ""

    token = peek()
    if re.fullmatch(r"(?:\d{1,5}[smhdwدسي])+", token):
        seconds = sum(int(n) * UNITS[u] for n, u in re.findall(r"(\d+)(\D)", token))
        advance()
        if not 1 <= seconds <= 5 * 366 * 86400:
            raise UserError("المدة لازم تكون أقل من 5 سنين.")
        due = (now.astimezone(timezone.utc) + timedelta(seconds=seconds)).astimezone(now.tzinfo)
        return When(due, "", rest)

    repeat, day, weekday = "", None, None
    if token in REPEAT:
        repeat = REPEAT[token]
        advance()
        token = peek()
    if token in ("tomorrow", "بكرا", "بكرة", "بكره"):
        day = now.date() + timedelta(days=1)
        advance()
    elif token in ("today", "اليوم"):
        day = now.date()
        advance()
    elif token in WEEKDAYS:
        weekday = WEEKDAYS[token]
        day = now.date() + timedelta(days=(weekday - now.weekday()) % 7)
        advance()
    elif (parsed := _parse_date(token, now.date())) is not None:
        day = parsed
        advance()

    m = re.fullmatch(r"(\d{1,2}):(\d{2})(am|pm|ص|م)?", peek())
    if not m:
        raise UserError(REMIND_HELP)
    advance()
    hour, minute, half = int(m[1]), int(m[2]), m[3]
    if half is None and peek() in ("am", "pm", "ص", "م"):
        half = peek()
        advance()
    if half is not None:
        if not 1 <= hour <= 12:
            raise UserError("الوقت مو صحيح.")
        hour = hour % 12 + (12 if half in ("pm", "م") else 0)
    if hour > 23 or minute > 59:
        raise UserError("الوقت مو صحيح.")

    due = datetime.combine(day or now.date(), time(hour, minute), now.tzinfo)
    if due <= now:
        if repeat:
            due = next_due(due, repeat, due.day, now)
        elif weekday is not None:
            due += timedelta(days=7)
        elif day is None:
            due += timedelta(days=1)
        else:
            raise UserError("هالموعد راح! حط وقت جاي.")
    if due.date() > now.date() + timedelta(days=5 * 366):
        raise UserError("الموعد لازم يكون خلال 5 سنين.")
    return When(due, repeat, rest)


def next_due(due: datetime, repeat: str, anchor_day: int, now: datetime) -> datetime:
    """الموعد الجاي بعد now، بنفس الساعة المحلية."""
    while due <= now:
        if repeat == "monthly":
            y, m = (due.year + 1, 1) if due.month == 12 else (due.year, due.month + 1)
            due = due.replace(year=y, month=m, day=min(anchor_day, calendar.monthrange(y, m)[1]))
        else:
            due += timedelta(days=7 if repeat == "weekly" else 1)
    return due


class Storage:
    def __init__(self, path: Path):
        self.db = sqlite3.connect(path, isolation_level=None)
        self.db.row_factory = sqlite3.Row
        self.db.executescript("""
            PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS templates(
                chat_id INTEGER PRIMARY KEY, file TEXT NOT NULL, name TEXT NOT NULL, pages TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS reminders(
                id INTEGER PRIMARY KEY AUTOINCREMENT, chat_id INTEGER NOT NULL, thread_id INTEGER,
                user_id INTEGER NOT NULL, user_name TEXT NOT NULL, text TEXT NOT NULL,
                reply_id INTEGER, due INTEGER NOT NULL, repeat TEXT NOT NULL, anchor_day INTEGER NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0, next_try INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS reminders_next ON reminders(next_try);
        """)

    # القوالب
    def set_template(self, chat_id: int, t: Template) -> None:
        self.db.execute("INSERT OR REPLACE INTO templates VALUES(?,?,?,?)",
                        (chat_id, str(t.path), t.name, json.dumps(t.pages)))

    def get_template(self, chat_id: int) -> Template | None:
        row = self.db.execute("SELECT * FROM templates WHERE chat_id=?", (chat_id,)).fetchone()
        if not row or not Path(row["file"]).exists():
            return None
        return Template(Path(row["file"]), row["name"], [tuple(p) for p in json.loads(row["pages"])])

    # التذكيرات
    def add_reminder(self, chat_id, thread_id, user_id, user_name, when: When, reply_id) -> int:
        count = self.db.execute("SELECT COUNT(*) FROM reminders WHERE user_id=?", (user_id,)).fetchone()[0]
        if count >= config.MAX_REMINDERS_PER_USER:
            raise UserError(f"وصلت للحد الأقصى ({count} تذكير). احذف شي منهم بـ /delremind")
        due = int(when.due.timestamp())
        return self.db.execute(
            "INSERT INTO reminders(chat_id,thread_id,user_id,user_name,text,reply_id,due,repeat,anchor_day,next_try)"
            " VALUES(?,?,?,?,?,?,?,?,?,?)",
            (chat_id, thread_id, user_id, user_name, when.text, reply_id, due, when.repeat, when.due.day, due),
        ).lastrowid

    def list_reminders(self, chat_id: int, user_id: int) -> list[sqlite3.Row]:
        return self.db.execute("SELECT * FROM reminders WHERE chat_id=? AND user_id=? ORDER BY due",
                               (chat_id, user_id)).fetchall()

    def delete_reminder(self, rid: int, chat_id: int, user_id: int) -> bool:
        return self.db.execute("DELETE FROM reminders WHERE id=? AND chat_id=? AND user_id=?",
                               (rid, chat_id, user_id)).rowcount > 0

    def due_reminders(self, now: int) -> list[sqlite3.Row]:
        return self.db.execute("SELECT * FROM reminders WHERE next_try<=? ORDER BY next_try LIMIT 20",
                               (now,)).fetchall()

    def finish_reminder(self, r: sqlite3.Row, now: datetime) -> None:
        """بعد ما انبعت: احذفه، أو انقله للموعد الجاي إذا متكرر."""
        if not r["repeat"]:
            self.db.execute("DELETE FROM reminders WHERE id=?", (r["id"],))
            return
        due = datetime.fromtimestamp(r["due"], now.tzinfo)
        ts = int(next_due(due, r["repeat"], r["anchor_day"], now).timestamp())
        self.db.execute("UPDATE reminders SET due=?, next_try=?, attempts=0 WHERE id=?", (ts, ts, r["id"]))

    def retry_later(self, r: sqlite3.Row, now: int) -> None:
        delay = min(10 * 2 ** min(r["attempts"], 10), 600)
        self.db.execute("UPDATE reminders SET attempts=attempts+1, next_try=? WHERE id=?", (now + delay, r["id"]))

    def migrate_chat(self, old: int, new: int) -> None:
        """المجموعة العادية لما تترقّى لـ supergroup بيتغير رقمها."""
        self.db.execute("UPDATE OR REPLACE templates SET chat_id=? WHERE chat_id=?", (new, old))
        self.db.execute("UPDATE reminders SET chat_id=? WHERE chat_id=?", (new, old))
