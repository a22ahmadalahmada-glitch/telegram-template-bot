//! كل الإعدادات من متغيرات البيئة (أو ملف .env).
use std::{collections::HashSet, path::PathBuf, sync::LazyLock};

use chrono_tz::Tz;

pub static CONFIG: LazyLock<Config> = LazyLock::new(Config::load);

pub struct Config {
    pub bot_token: String,
    pub max_concurrent_images: usize,
    pub max_concurrent_videos: usize,
    pub max_items_per_session: usize,
    pub max_zip_files: usize,
    pub max_zip_total_mb: u64,
    pub max_dimension: u32,
    pub send_as_photo: bool,
    pub session_timeout_min: u64,
    pub video_timeout_sec: u64,
    pub timezone: Tz,
    pub max_reminders_per_user: i64,
    pub allowed_ids: HashSet<i64>,
    pub data_dir: PathBuf,
    pub max_download_mb: u64,
    pub max_upload_mb: u64,
    pub bot_api_url: String,
    pub bot_api_local: bool,
}

fn fail(msg: String) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

fn text(name: &str, default: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => v.trim().to_owned(),
        _ => default.to_owned(),
    }
}

fn number(name: &str, default: u32) -> u32 {
    let raw = text(name, &default.to_string());
    match raw.parse() {
        Ok(v) if v >= 1 => v,
        _ => fail(format!("{name} لازم يكون رقم 1 أو أكتر، والقيمة الحالية: {raw}")),
    }
}

impl Config {
    fn load() -> Self {
        dotenvy::dotenv().ok();
        let tz = text("TIMEZONE", "Asia/Damascus");
        Self {
            bot_token: text("BOT_TOKEN", ""),
            max_concurrent_images: number("MAX_CONCURRENT_IMAGES", 3) as usize,
            max_concurrent_videos: number("MAX_CONCURRENT_VIDEOS", 1) as usize,
            max_items_per_session: number("MAX_ITEMS_PER_SESSION", 50) as usize,
            max_zip_files: number("MAX_ZIP_FILES", 100) as usize,
            max_zip_total_mb: number("MAX_ZIP_TOTAL_MB", 500).into(),
            max_dimension: number("MAX_DIMENSION", 4096),
            send_as_photo: text("SEND_AS", "document").eq_ignore_ascii_case("photo"),
            session_timeout_min: number("SESSION_TIMEOUT_MIN", 15).into(),
            video_timeout_sec: number("VIDEO_TIMEOUT_SEC", 1800).into(),
            timezone: tz.parse().unwrap_or_else(|_| fail(format!("TIMEZONE مو معروفة: {tz}"))),
            max_reminders_per_user: number("MAX_REMINDERS_PER_USER", 50).into(),
            allowed_ids: text("ALLOWED_IDS", "")
                .split([',', ' '])
                .filter(|s| !s.is_empty())
                .map(|s| s.parse().unwrap_or_else(|_| fail(format!("ALLOWED_IDS فيها قيمة غلط: {s}"))))
                .collect(),
            data_dir: std::path::absolute(text("DATA_DIR", "./data")).expect("DATA_DIR"),
            max_download_mb: number("MAX_DOWNLOAD_MB", 20).into(),
            max_upload_mb: number("MAX_UPLOAD_MB", 50).into(),
            bot_api_url: text("BOT_API_URL", ""),
            bot_api_local: matches!(text("BOT_API_LOCAL", "0").to_lowercase().as_str(), "1" | "true" | "yes"),
        }
    }
}
