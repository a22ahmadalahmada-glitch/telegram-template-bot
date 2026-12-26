//! التخزين (SQLite) وفهم مواعيد التذكير.
use std::{path::Path, sync::LazyLock, sync::Mutex, sync::MutexGuard};

use chrono::{DateTime, Datelike, Days, Duration, LocalResult, Months, NaiveDate, NaiveDateTime, TimeZone};
use chrono_tz::Tz;
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::{
    config::CONFIG,
    error::{user, Result},
    media::{latin_digits, Template},
};

pub const REMIND_HELP: &str = "طريقة التذكير:
/remind 10m اشرب مي
/remind 2h30m اتصل بالعميل
/remind 18:00 اجتماع
/remind بكرا 09:30 تسليم التصميم
/remind 2027-01-15 10:00 تجديد العقد
/remind daily 09:00 انشر الستوري
/remind weekly الأحد 10:00 تقرير الأسبوع
/remind monthly 01/02/2027 12:00 الفواتير

أو رد على أي رسالة بـ /remind 1h لذكّرك فيها.
الوحدات: m دقيقة، h ساعة، d يوم، w أسبوع.";

fn repeat_kind(token: &str) -> Option<&'static str> {
    Some(match token {
        "daily" | "يومي" | "يوميا" | "يومياً" => "daily",
        "weekly" | "اسبوعي" | "أسبوعي" => "weekly",
        "monthly" | "شهري" => "monthly",
        _ => return None,
    })
}

pub fn repeat_label(repeat: &str) -> &'static str {
    match repeat {
        "daily" => " (كل يوم)",
        "weekly" => " (كل أسبوع)",
        "monthly" => " (كل شهر)",
        _ => "",
    }
}

fn weekday(token: &str) -> Option<i64> {
    Some(match token {
        "mon" | "monday" | "الاتنين" | "الاثنين" | "الإثنين" => 0,
        "tue" | "tuesday" | "التلاتا" | "الثلاثاء" => 1,
        "wed" | "wednesday" | "الاربعا" | "الأربعاء" | "الاربعاء" => 2,
        "thu" | "thursday" | "الخميس" => 3,
        "fri" | "friday" | "الجمعة" | "الجمعه" => 4,
        "sat" | "saturday" | "السبت" => 5,
        "sun" | "sunday" | "الاحد" | "الأحد" => 6,
        _ => return None,
    })
}

fn unit_seconds(unit: &str) -> i64 {
    match unit {
        "s" => 1,
        "m" | "د" => 60,
        "h" | "س" => 3600,
        "d" | "ي" => 86400,
        _ => 604_800,
    }
}

#[derive(Debug, PartialEq)]
pub struct When {
    pub due: DateTime<Tz>,
    pub repeat: &'static str,
    pub text: String,
}

fn parse_date(token: &str, today: NaiveDate) -> Result<Option<NaiveDate>> {
    static ISO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([0-9]{4})-([0-9]{1,2})-([0-9]{1,2})$").unwrap());
    static DMY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([0-9]{1,2})/([0-9]{1,2})(?:/([0-9]{4}))?$").unwrap());
    let date = if let Some(m) = ISO.captures(token) {
        NaiveDate::from_ymd_opt(m[1].parse()?, m[2].parse()?, m[3].parse()?)
    } else if let Some(m) = DMY.captures(token) {
        let year = m.get(3).map_or(Ok(today.year()), |y| y.as_str().parse())?;
        NaiveDate::from_ymd_opt(year, m[2].parse()?, m[1].parse()?)
    } else {
        return Ok(None);
    };
    match date {
        Some(d) => Ok(Some(d)),
        None => user(format!("التاريخ {token} مو صحيح.")),
    }
}

/// وقت محلي ← وقت حقيقي. إذا الساعة مو موجودة (تقديم الساعة) مننطّ ساعة لقدام.
fn localize(naive: NaiveDateTime, tz: Tz) -> DateTime<Tz> {
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(d) | LocalResult::Ambiguous(d, _) => d,
        LocalResult::None => {
            let later = naive + Duration::hours(1);
            tz.from_local_datetime(&later).earliest().unwrap_or_else(|| tz.from_utc_datetime(&naive))
        }
    }
}

/// بيقرا الكلام كلمة كلمة، وبيترك النص الأصلي متل ما هو.
struct Words<'a>(&'a str);

impl<'a> Words<'a> {
    fn peek(&self) -> String {
        latin_digits(self.0.split_whitespace().next().unwrap_or("")).to_lowercase()
    }
    fn advance(&mut self) {
        self.0 = self.0.split_once(char::is_whitespace).map_or("", |(_, rest)| rest.trim_start());
    }
}

pub fn parse_when(args: &str, now: DateTime<Tz>) -> Result<When> {
    static DURATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[0-9]{1,5}[smhdwدسي])+$").unwrap());
    static PART: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([0-9]+)([^0-9])").unwrap());
    static TIME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([0-9]{1,2}):([0-9]{2})(am|pm|ص|م)?$").unwrap());
    let mut words = Words(args.trim());
    let mut token = words.peek();

    if DURATION.is_match(&token) {
        let mut seconds = 0;
        for m in PART.captures_iter(&token) {
            seconds += m[1].parse::<i64>()? * unit_seconds(&m[2]);
        }
        words.advance();
        if !(1..=5 * 366 * 86400).contains(&seconds) {
            return user("المدة لازم تكون أقل من 5 سنين.");
        }
        return Ok(When { due: now + Duration::seconds(seconds), repeat: "", text: words.0.into() });
    }

    let today = now.date_naive();
    let (mut repeat, mut day, mut by_weekday) = ("", None, false);
    if let Some(r) = repeat_kind(&token) {
        repeat = r;
        words.advance();
        token = words.peek();
    }
    if matches!(token.as_str(), "tomorrow" | "بكرا" | "بكرة" | "بكره") {
        day = Some(today + Days::new(1));
    } else if matches!(token.as_str(), "today" | "اليوم") {
        day = Some(today);
    } else if let Some(w) = weekday(&token) {
        by_weekday = true;
        let ahead = (w - i64::from(today.weekday().num_days_from_monday())).rem_euclid(7);
        day = Some(today + Duration::days(ahead));
    } else if let Some(d) = parse_date(&token, today)? {
        day = Some(d);
    }
    if day.is_some() {
        words.advance();
    }

    let token = words.peek();
    let Some(m) = TIME.captures(&token) else { return user(REMIND_HELP) };
    words.advance();
    let (mut hour, minute): (u32, u32) = (m[1].parse()?, m[2].parse()?);
    let mut half = m.get(3).map(|h| h.as_str().to_owned());
    if half.is_none() && matches!(words.peek().as_str(), "am" | "pm" | "ص" | "م") {
        half = Some(words.peek());
        words.advance();
    }
    if let Some(half) = half {
        if !(1..=12).contains(&hour) {
            return user("الوقت مو صحيح.");
        }
        hour = hour % 12 + if matches!(half.as_str(), "pm" | "م") { 12 } else { 0 };
    }
    let Some(naive) = day.unwrap_or(today).and_hms_opt(hour, minute, 0) else { return user("الوقت مو صحيح.") };

    let mut due = localize(naive, now.timezone());
    if due <= now {
        if !repeat.is_empty() {
            due = next_due(due, repeat, due.day(), now);
        } else if by_weekday {
            due = localize(naive + Days::new(7), now.timezone());
        } else if day.is_none() {
            due = localize(naive + Days::new(1), now.timezone());
        } else {
            return user("هالموعد راح! حط وقت جاي.");
        }
    }
    if due.date_naive() > today + Days::new(5 * 366) {
        return user("الموعد لازم يكون خلال 5 سنين.");
    }
    Ok(When { due, repeat, text: words.0.into() })
}

/// الموعد الجاي بعد now، بنفس الساعة المحلية.
pub fn next_due(due: DateTime<Tz>, repeat: &str, anchor_day: u32, now: DateTime<Tz>) -> DateTime<Tz> {
    let mut naive = due.naive_local();
    loop {
        let candidate = localize(naive, now.timezone());
        if candidate > now {
            return candidate;
        }
        naive = match repeat {
            "monthly" => {
                let first = naive.with_day(1).expect("day 1 exists") + Months::new(1);
                (28..=anchor_day).rev().find_map(|d| first.with_day(d)).unwrap_or(first + Days::new(u64::from(anchor_day.min(28)) - 1))
            }
            "weekly" => naive + Days::new(7),
            _ => naive + Days::new(1),
        };
    }
}

pub struct Reminder {
    pub id: i64,
    pub chat_id: i64,
    pub thread_id: Option<i32>,
    pub user_id: i64,
    pub user_name: String,
    pub text: String,
    pub reply_id: Option<i32>,
    pub due: i64,
    pub repeat: String,
    pub anchor_day: u32,
    pub attempts: u32,
}

impl Reminder {
    fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            chat_id: r.get("chat_id")?,
            thread_id: r.get("thread_id")?,
            user_id: r.get("user_id")?,
            user_name: r.get("user_name")?,
            text: r.get("text")?,
            reply_id: r.get("reply_id")?,
            due: r.get("due")?,
            repeat: r.get("repeat")?,
            anchor_day: r.get("anchor_day")?,
            attempts: r.get("attempts")?,
        })
    }

    pub fn due_local(&self) -> DateTime<Tz> {
        CONFIG.timezone.timestamp_opt(self.due, 0).unwrap()
    }
}

pub struct Storage(Mutex<Connection>);

impl Storage {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS templates(
                chat_id INTEGER PRIMARY KEY, file TEXT NOT NULL, name TEXT NOT NULL, pages TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS reminders(
                id INTEGER PRIMARY KEY AUTOINCREMENT, chat_id INTEGER NOT NULL, thread_id INTEGER,
                user_id INTEGER NOT NULL, user_name TEXT NOT NULL, text TEXT NOT NULL,
                reply_id INTEGER, due INTEGER NOT NULL, repeat TEXT NOT NULL, anchor_day INTEGER NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0, next_try INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS reminders_next ON reminders(next_try);",
        )?;
        Ok(Self(Mutex::new(db)))
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    // القوالب
    pub fn set_template(&self, chat_id: i64, t: &Template) -> Result<()> {
        self.db().execute(
            "INSERT OR REPLACE INTO templates VALUES(?,?,?,?)",
            params![chat_id, t.path.to_string_lossy(), t.name, serde_json::to_string(&t.pages)?],
        )?;
        Ok(())
    }

    pub fn get_template(&self, chat_id: i64) -> Result<Option<Template>> {
        let row: Option<(String, String, String)> = self
            .db()
            .query_row("SELECT file, name, pages FROM templates WHERE chat_id=?", [chat_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        Ok(match row {
            Some((file, name, pages)) if Path::new(&file).exists() => {
                Some(Template { path: file.into(), name, pages: serde_json::from_str(&pages)? })
            }
            _ => None,
        })
    }

    // التذكيرات
    pub fn add_reminder(
        &self, chat_id: i64, thread_id: Option<i32>, user_id: i64, user_name: &str, when: &When, reply_id: Option<i32>,
    ) -> Result<i64> {
        let db = self.db();
        let count: i64 = db.query_row("SELECT COUNT(*) FROM reminders WHERE user_id=?", [user_id], |r| r.get(0))?;
        if count >= CONFIG.max_reminders_per_user {
            return user(format!("وصلت للحد الأقصى ({count} تذكير). احذف شي منهم بـ /delremind"));
        }
        let due = when.due.timestamp();
        db.execute(
            "INSERT INTO reminders(chat_id,thread_id,user_id,user_name,text,reply_id,due,repeat,anchor_day,next_try)
             VALUES(?,?,?,?,?,?,?,?,?,?)",
            params![chat_id, thread_id, user_id, user_name, when.text, reply_id, due, when.repeat, when.due.day(), due],
        )?;
        Ok(db.last_insert_rowid())
    }

    pub fn list_reminders(&self, chat_id: i64, user_id: i64) -> Result<Vec<Reminder>> {
        let db = self.db();
        let mut q = db.prepare("SELECT * FROM reminders WHERE chat_id=? AND user_id=? ORDER BY due")?;
        let rows = q.query_map([chat_id, user_id], Reminder::from_row)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn delete_reminder(&self, id: i64, chat_id: i64, user_id: i64) -> Result<bool> {
        Ok(self.db().execute("DELETE FROM reminders WHERE id=? AND chat_id=? AND user_id=?", [id, chat_id, user_id])? > 0)
    }

    pub fn due_reminders(&self, now: i64) -> Result<Vec<Reminder>> {
        let db = self.db();
        let mut q = db.prepare("SELECT * FROM reminders WHERE next_try<=? ORDER BY next_try LIMIT 20")?;
        let rows = q.query_map([now], Reminder::from_row)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// بعد ما انبعت: احذفه، أو انقله للموعد الجاي إذا متكرر.
    pub fn finish_reminder(&self, r: &Reminder, now: DateTime<Tz>) -> Result<()> {
        if r.repeat.is_empty() {
            self.db().execute("DELETE FROM reminders WHERE id=?", [r.id])?;
        } else {
            let ts = next_due(r.due_local(), &r.repeat, r.anchor_day, now).timestamp();
            self.db().execute("UPDATE reminders SET due=?, next_try=?, attempts=0 WHERE id=?", [ts, ts, r.id])?;
        }
        Ok(())
    }

    pub fn retry_later(&self, r: &Reminder, now: i64) -> Result<()> {
        let delay = (10 * 2_i64.pow(r.attempts.min(10))).min(600);
        self.db()
            .execute("UPDATE reminders SET attempts=attempts+1, next_try=? WHERE id=?", [now + delay, r.id])?;
        Ok(())
    }

    /// المجموعة العادية لما تترقّى لـ supergroup بيتغير رقمها.
    pub fn migrate_chat(&self, old: i64, new: i64) -> Result<()> {
        let db = self.db();
        db.execute("UPDATE OR REPLACE templates SET chat_id=? WHERE chat_id=?", [new, old])?;
        db.execute("UPDATE reminders SET chat_id=? WHERE chat_id=?", [new, old])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Tz> {
        let naive = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap();
        chrono_tz::Asia::Damascus.from_local_datetime(&naive).unwrap()
    }

    /// 2026-12-26 = يوم سبت
    fn when(args: &str) -> String {
        match parse_when(args, at("2026-12-26 15:43")) {
            Ok(w) => format!("{}|{}|{}", w.due.format("%Y-%m-%d %H:%M"), w.repeat, w.text),
            Err(_) => "error".into(),
        }
    }

    #[test]
    fn parses_schedules() {
        for (input, expected) in [
            ("10m اشرب مي", "2026-12-26 15:53||اشرب مي"),
            ("2h30m x\ny", "2026-12-26 18:13||x\ny"),
            ("٣س x", "2026-12-26 18:43||x"),
            ("18:00 x", "2026-12-26 18:00||x"),
            ("9:00 x", "2026-12-27 09:00||x"),
            ("9:00 pm x", "2026-12-26 21:00||x"),
            ("12:15am x", "2026-12-27 00:15||x"),
            ("بكرا ٩:٣٠م x", "2026-12-27 21:30||x"),
            ("السبت 10:00 x", "2027-01-02 10:00||x"),
            ("sat 16:00 x", "2026-12-26 16:00||x"),
            ("weekly الأحد 10:00 x", "2026-12-27 10:00|weekly|x"),
            ("daily 09:00 x", "2026-12-27 09:00|daily|x"),
            ("monthly 31/01/2026 12:00 x", "2026-12-31 12:00|monthly|x"),
            ("2027-01-15 10:00 x", "2027-01-15 10:00||x"),
            ("2026-12-01 10:00 x", "error"),
            ("31/02/2027 10:00 x", "error"),
            ("25:00 x", "error"),
            ("13:00pm x", "error"),
            ("hello", "error"),
            ("", "error"),
            ("99999w x", "error"),
        ] {
            assert_eq!(when(input), expected, "{input}");
        }
    }

    #[test]
    fn monthly_keeps_anchor_day() {
        let feb = next_due(at("2027-01-31 12:00"), "monthly", 31, at("2027-01-31 12:00"));
        assert_eq!(feb, at("2027-02-28 12:00"));
        assert_eq!(next_due(feb, "monthly", 31, feb), at("2027-03-31 12:00"));
        assert_eq!(next_due(at("2027-01-05 12:00"), "monthly", 5, at("2027-01-05 12:00")), at("2027-02-05 12:00"));
    }
}
