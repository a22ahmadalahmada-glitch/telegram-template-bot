//! بوت تلجرام: قالب .ai على الصور والفيديو + تذكيرات + ضغط ملفات.
mod config;
mod error;
mod media;
mod storage;

use std::{
    collections::{hash_map::Entry, HashMap, VecDeque},
    future::IntoFuture,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use chrono::Utc;
use teloxide::{
    net::Download,
    prelude::*,
    types::{
        BotCommand, ChatAction, FileId, FileMeta, InputFile, Me, MessageId, ParseMode, ReplyParameters, ThreadId,
    },
    ApiError, RequestError,
};
use tokio::sync::Semaphore;

use config::CONFIG;
use error::{user, Error, Result};
use media::{Options, Template};
use storage::{parse_when, repeat_label, Reminder, Storage, REMIND_HELP};

const MB: u64 = 1024 * 1024;

const HELP: &str = "أهلين! هي أوامري:

🎨 /template – ابعت القالب بصيغة .ai (كل محادثة أو مجموعة إلها قالبها)
🖼 /photo – ركّب القالب على الصور
🎬 /video – ركّب القالب على الفيديو
🗜 /zip اسم – اجمع ملفات واضغطها
⏰ /remind – تذكير بموعد أو متكرر
📋 /reminders – تذكيراتك، و /delremind رقم لحذف واحد
✅ /done – خلصت إرسال   ❌ /cancel – إلغاء

خيارات /photo و /video:
• القياس: 1080x1350 أو post / portrait / story / landscape أو original
• fit: الصورة كاملة بدون قص
• stretch: مط القالب ليعبّي القياس
• p2: الآرتبورد التاني من القالب
مثال: /photo story fit

بالمجموعات اعملولي تاغ: /photo@{username} أو @{username} /photo
وفيك ترد على صورة أو ألبوم بنفس الطريقة.";

const NO_TEMPLATE: &str = "ما في قالب لهالمحادثة لسا. ابعت /template بالأول.";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Photo,
    Video,
    File,
}

#[derive(Clone)]
struct Item {
    kind: Kind,
    file_id: FileId,
    size: u64,
    name: String,
    message_id: MessageId,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Photo,
    Video,
    Zip,
    Template,
}

struct Session {
    mode: Mode,
    opts: Options,
    items: Vec<Item>,
    count: usize,
    name: String,
    /// تنبيه اختلاف القياس مرة وحدة بالجلسة
    warned: Arc<AtomicBool>,
    full: bool,
    touched: Instant,
}

impl Session {
    fn new(mode: Mode) -> Self {
        Self {
            mode,
            opts: Options::default(),
            items: Vec::new(),
            count: 0,
            name: "files".into(),
            warned: Arc::default(),
            full: false,
            touched: Instant::now(),
        }
    }
}

/// مين بعت ووين منرد.
#[derive(Clone)]
struct Ctx {
    chat: ChatId,
    private: bool,
    user: i64,
    user_name: String,
    thread: Option<ThreadId>,
    msg: MessageId,
}

impl Ctx {
    fn key(&self) -> (i64, i64) {
        (self.chat.0, self.user)
    }
}

fn reply_to(id: MessageId) -> ReplyParameters {
    ReplyParameters::new(id).allow_sending_without_reply()
}

fn extract_item(m: &Message) -> Option<Item> {
    let id = m.id.0;
    let make = |kind, file: &FileMeta, name: Option<&String>, fallback: String| {
        // لما تلجرام ما بيبعت الحجم، المكتبة بتحط u32::MAX
        let size = if file.size == u32::MAX { 0 } else { file.size.into() };
        let name = name.cloned().unwrap_or(fallback);
        Some(Item { kind, file_id: file.id.clone(), size, name, message_id: m.id })
    };
    if let Some(p) = m.photo().and_then(|p| p.last()) {
        make(Kind::Photo, &p.file, None, format!("photo_{id}.jpg"))
    } else if let Some(v) = m.video() {
        make(Kind::Video, &v.file, v.file_name.as_ref(), format!("video_{id}.mp4"))
    } else if let Some(a) = m.animation() {
        make(Kind::Video, &a.file, a.file_name.as_ref(), format!("animation_{id}.mp4"))
    } else if let Some(d) = m.document() {
        let mime = d.mime_type.as_ref().map(|m| m.essence_str().to_owned()).unwrap_or_default();
        let kind = match mime.as_str() {
            "image/jpeg" | "image/png" | "image/webp" | "image/bmp" | "image/tiff" => Kind::Photo,
            m if m.starts_with("video/") => Kind::Video,
            _ => Kind::File,
        };
        make(kind, &d.file, d.file_name.as_ref(), format!("file_{id}"))
    } else if let Some(a) = m.audio() {
        make(Kind::File, &a.file, a.file_name.as_ref(), format!("audio_{id}.mp3"))
    } else if let Some(v) = m.voice() {
        make(Kind::File, &v.file, None, format!("voice_{id}.ogg"))
    } else if let Some(v) = m.video_note() {
        make(Kind::Video, &v.file, None, format!("video_note_{id}.mp4"))
    } else {
        None
    }
}

struct Parsed {
    cmd: String,
    args: String,
    tagged: bool,
}

/// بيفصل أول كلمة عن الباقي.
fn first_word(s: &str) -> (&str, &str) {
    let s = s.trim();
    s.split_once(char::is_whitespace).map_or((s, ""), |(a, b)| (a, b.trim_start()))
}

/// بيفهم /photo@bot و @bot /photo و /photo @bot
fn parse_command(text: &str, username: &str) -> Option<Parsed> {
    let tag = format!("@{username}").to_lowercase();
    let (mut word, mut rest) = first_word(text);
    let mut tagged = false;
    if word.to_lowercase() == tag {
        tagged = true;
        (word, rest) = first_word(rest);
    }
    let Some(command) = word.strip_prefix('/') else {
        return tagged.then(|| Parsed { cmd: "help".into(), args: String::new(), tagged: true });
    };
    let cmd = match command.split_once('@') {
        Some((cmd, target)) if target.eq_ignore_ascii_case(username) => {
            tagged = true;
            cmd
        }
        Some(_) => return None, // الأمر لبوت تاني
        None => command,
    };
    let (next, after) = first_word(rest);
    if next.to_lowercase() == tag {
        tagged = true;
        rest = after;
    }
    Some(Parsed { cmd: cmd.to_lowercase(), args: rest.trim().to_owned(), tagged })
}

/// تلجرام بيقول «استنى» لما نبعت كتير بسرعة، فمنستنى ومنعيد.
async fn retry<T, R, F>(make: F) -> std::result::Result<T, RequestError>
where
    F: Fn() -> R,
    R: IntoFuture<Output = std::result::Result<T, RequestError>>,
{
    for _ in 0..5 {
        match make().await {
            Err(RequestError::RetryAfter(s)) => tokio::time::sleep(s.duration() + Duration::from_secs(1)).await,
            result => return result,
        }
    }
    make().await
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Albums {
    items: HashMap<(i64, String), Vec<Item>>,
    order: VecDeque<(i64, String)>,
}

struct App {
    bot: Bot,
    username: String,
    templates_dir: PathBuf,
    store: Storage,
    sessions: Mutex<HashMap<(i64, i64), Session>>,
    albums: Mutex<Albums>,
    image_slots: Semaphore,
    video_slots: Semaphore,
    zip_slots: Semaphore,
}

impl App {
    fn new(bot: Bot, username: String) -> Result<Self> {
        let templates_dir = CONFIG.data_dir.join("templates");
        std::fs::create_dir_all(&templates_dir)?;
        Ok(Self {
            bot,
            username,
            templates_dir,
            store: Storage::open(&CONFIG.data_dir.join("bot.db"))?,
            sessions: Mutex::default(),
            albums: Mutex::default(),
            image_slots: Semaphore::new(CONFIG.max_concurrent_images),
            video_slots: Semaphore::new(CONFIG.max_concurrent_videos),
            zip_slots: Semaphore::new(1),
        })
    }

    // ---------- استقبال الرسائل ----------
    // رسائل كل محادثة بتوصل بالترتيب، فالشغل التقيل بينطلق لحاله بـ spawn.
    async fn on_message(self: Arc<Self>, m: Message) {
        if let Some(new) = m.migrate_to_chat_id() {
            if let Err(e) = self.store.migrate_chat(m.chat.id.0, new.0) {
                log::error!("migrate: {e:?}");
            }
            return;
        }
        let Some(from) = m.from.as_ref().filter(|u| !u.is_bot || m.sender_chat.is_some()) else { return };
        let ctx = Ctx {
            chat: m.chat.id,
            private: m.chat.is_private(),
            user: from.id.0 as i64,
            user_name: from.full_name(),
            thread: m.thread_id.filter(|_| m.is_topic_message),
            msg: m.id,
        };
        if let Err(e) = self.route(&ctx, &m).await {
            self.report(&ctx, e, None).await;
        }
    }

    async fn report(&self, ctx: &Ctx, e: Error, reply: Option<MessageId>) {
        match e {
            Error::User(text) => self.say_to(ctx, &text, reply).await,
            Error::Other(e) => {
                log::error!("chat {}: {e}", ctx.chat);
                self.say_to(ctx, "صار خطأ غير متوقع، جرّب مرة تانية.", reply).await;
            }
        }
    }

    async fn say(&self, ctx: &Ctx, text: &str) {
        self.say_to(ctx, text, None).await;
    }

    async fn say_to(&self, ctx: &Ctx, text: &str, reply: Option<MessageId>) {
        let send = || {
            let mut r = self.bot.send_message(ctx.chat, text).reply_parameters(reply_to(reply.unwrap_or(ctx.msg)));
            r.message_thread_id = ctx.thread;
            r
        };
        if let Err(e) = retry(send).await {
            log::warn!("could not send to {}: {e}", ctx.chat);
        }
    }

    /// بتشغّل مهمة بالخلفية، وإذا فشلت بتخبر المستخدم.
    fn spawn<F>(self: &Arc<Self>, ctx: &Ctx, reply: Option<MessageId>, job: impl FnOnce(Arc<Self>, Ctx) -> F)
    where
        F: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        let (app, ctx) = (self.clone(), ctx.clone());
        let job = job(app.clone(), ctx.clone());
        tokio::spawn(async move {
            if let Err(e) = job.await {
                app.report(&ctx, e, reply).await;
            }
        });
    }

    async fn route(self: &Arc<Self>, ctx: &Ctx, m: &Message) -> Result<()> {
        let parsed = parse_command(m.text().or(m.caption()).unwrap_or(""), &self.username);
        let allowed = &CONFIG.allowed_ids;
        if !allowed.is_empty() && !allowed.contains(&ctx.chat.0) && !allowed.contains(&ctx.user) {
            if ctx.private || parsed.is_some_and(|p| p.tagged) {
                let text = format!("ما عندك صلاحية تستعمل البوت.\nرقمك: {}\nرقم المحادثة: {}", ctx.user, ctx.chat);
                self.say(ctx, &text).await;
            }
            return Ok(());
        }

        let item = extract_item(m);
        let first_of_album = item.as_ref().is_none_or(|item| self.remember_album(m, item));
        let open = self.has_session(ctx);
        if let Some(p) = parsed {
            if ctx.private || p.tagged || (open && matches!(p.cmd.as_str(), "done" | "cancel")) {
                return self.command(ctx, m, p, item).await;
            }
        }
        let Some(item) = item else { return Ok(()) };
        if open {
            let mut sessions = lock(&self.sessions);
            if let Entry::Occupied(mut s) = sessions.entry(ctx.key()) {
                if s.get().mode == Mode::Template {
                    s.remove();
                    self.spawn(ctx, None, |app, ctx| async move { app.set_template(&ctx, item).await });
                } else {
                    self.feed(ctx, s.get_mut(), vec![item]);
                }
            }
        } else if ctx.private {
            if item.name.to_lowercase().ends_with(".ai") {
                self.spawn(ctx, None, |app, ctx| async move { app.set_template(&ctx, item).await });
            } else if first_of_album {
                self.say(ctx, "شو بدك اعمل فيها؟ ابعت /photo أو /video أو /zip بالأول، وبعدين الملفات.").await;
            }
        }
        Ok(())
    }

    /// بترجّع true إذا هي أول رسالة بالألبوم (أو مو ألبوم أصلاً).
    fn remember_album(&self, m: &Message, item: &Item) -> bool {
        let Some(group) = m.media_group_id() else { return true };
        let key = (m.chat.id.0, group.0.clone());
        let mut albums = lock(&self.albums);
        let list = albums.items.entry(key.clone()).or_default();
        list.push(item.clone());
        if list.len() > 1 {
            return false;
        }
        albums.order.push_back(key);
        if albums.order.len() > 500 {
            if let Some(old) = albums.order.pop_front() {
                albums.items.remove(&old);
            }
        }
        true
    }

    fn album_or_item(&self, m: &Message) -> Vec<Item> {
        let Some(item) = extract_item(m) else { return Vec::new() };
        m.media_group_id()
            .and_then(|g| lock(&self.albums).items.get(&(m.chat.id.0, g.0.clone())).cloned())
            .unwrap_or_else(|| vec![item])
    }

    fn has_session(&self, ctx: &Ctx) -> bool {
        let mut sessions = lock(&self.sessions);
        let Some(s) = sessions.get_mut(&ctx.key()) else { return false };
        if s.touched.elapsed() > Duration::from_secs(CONFIG.session_timeout_min * 60) {
            sessions.remove(&ctx.key());
            return false;
        }
        s.touched = Instant::now();
        true
    }

    async fn command(self: &Arc<Self>, ctx: &Ctx, m: &Message, p: Parsed, item: Option<Item>) -> Result<()> {
        // الملفات المرفقة بالأمر نفسه، أو بالرسالة يلي رد عليها
        let own = if item.is_some() { self.album_or_item(m) } else { Vec::new() };
        let replied = m.reply_to_message().map(|r| self.album_or_item(r)).unwrap_or_default();
        let args = p.args.as_str();

        match p.cmd.as_str() {
            "start" | "help" => self.say(ctx, &HELP.replace("{username}", &self.username)).await,

            "template" => {
                if let Some(item) = own.into_iter().chain(replied).next() {
                    self.spawn(ctx, None, |app, ctx| async move { app.set_template(&ctx, item).await });
                    return Ok(());
                }
                lock(&self.sessions).insert(ctx.key(), Session::new(Mode::Template));
                let now = match self.store.get_template(ctx.chat.0)? {
                    Some(t) => format!("القالب الحالي: {}\n", t.name),
                    None => String::new(),
                };
                let text = format!("{now}ابعت ملف القالب .ai (محفوظ مع «Create PDF Compatible File»).");
                self.say(ctx, &text).await;
            }

            cmd @ ("photo" | "video") => {
                let mode = if cmd == "photo" { Mode::Photo } else { Mode::Video };
                let mut new = Session { opts: Options::parse(args)?, ..Session::new(mode) };
                if self.store.get_template(ctx.chat.0)?.is_none() {
                    return user(NO_TEMPLATE);
                }
                if !replied.is_empty() {
                    self.feed(ctx, &mut new, replied); // رد على صورة: منعالجها ومنخلص
                    return Ok(());
                }
                let ask = own.is_empty();
                self.feed(ctx, &mut new, own);
                lock(&self.sessions).insert(ctx.key(), new);
                if ask {
                    let what = if mode == Mode::Photo { "الصور" } else { "الفيديو" };
                    self.say(ctx, &format!("تمام، ابعت {what} هلأ. لما تخلص ابعت /done")).await;
                }
            }

            "zip" => {
                let name: String = media::safe_name(&args.replace('\n', " "), "files").chars().take(60).collect();
                let name = match name.to_lowercase().strip_suffix(".zip") {
                    Some(_) => name[..name.len() - 4].to_owned(),
                    None => name,
                };
                let name = if name.is_empty() { "files".to_owned() } else { name };
                let mut new = Session { name, ..Session::new(Mode::Zip) };
                if !replied.is_empty() {
                    self.feed(ctx, &mut new, replied);
                    self.spawn(ctx, None, |app, ctx| async move { app.make_zip(&ctx, new).await });
                    return Ok(());
                }
                self.feed(ctx, &mut new, own);
                lock(&self.sessions).insert(ctx.key(), new);
                self.say(ctx, "ابعت الملفات يلي بدك تضغطها، ولما تخلص ابعت /done").await;
            }

            "done" => {
                let session = lock(&self.sessions).remove(&ctx.key());
                match session {
                    None => return user("ما في شي مفتوح لسكّره."),
                    Some(s) if s.mode == Mode::Zip => {
                        self.spawn(ctx, None, |app, ctx| async move { app.make_zip(&ctx, s).await });
                    }
                    Some(_) => self.say(ctx, "تمام ✅ إذا في شي لسا عم يتعالج رح يوصلك.").await,
                }
            }

            "cancel" => {
                lock(&self.sessions).remove(&ctx.key());
                self.say(ctx, "تم الإلغاء.").await;
            }

            "remind" => self.remind(ctx, m, args).await?,

            "reminders" => {
                let mut lines = Vec::new();
                for r in self.store.list_reminders(ctx.chat.0, ctx.user)? {
                    let text: String = r.text.replace('\n', " ").chars().take(50).collect();
                    let text = if text.is_empty() { "رسالة" } else { &text };
                    let when = r.due_local().format("%Y-%m-%d %H:%M");
                    lines.push(format!("#{} – {when}{} – {text}", r.id, repeat_label(&r.repeat)));
                }
                let text: String = lines.join("\n").chars().take(4000).collect();
                self.say(ctx, if text.is_empty() { "ما عندك تذكيرات هون." } else { &text }).await;
            }

            "delremind" => {
                let Ok(id) = media::latin_digits(args).trim_start_matches('#').parse::<i64>() else {
                    return user("اكتب رقم التذكير، مثال: /delremind 3");
                };
                let ok = self.store.delete_reminder(id, ctx.chat.0, ctx.user)?;
                self.say(ctx, if ok { "انحذف ✅" } else { "ما لقيت تذكير إلك بهالرقم." }).await;
            }

            _ if ctx.private => self.say(ctx, "ما بعرف هالأمر. جرّب /help").await,
            _ => {}
        }
        Ok(())
    }

    /// بيوزّع الملفات حسب وضع الجلسة.
    fn feed(self: &Arc<Self>, ctx: &Ctx, s: &mut Session, items: Vec<Item>) {
        let limit = if s.mode == Mode::Zip { CONFIG.max_zip_files } else { CONFIG.max_items_per_session };
        for item in items {
            let wanted = match s.mode {
                Mode::Photo => Some((Kind::Photo, "صورة")),
                Mode::Video => Some((Kind::Video, "فيديو")),
                _ => None,
            };
            if let Some((_, need)) = wanted.filter(|(kind, _)| *kind != item.kind) {
                let text = format!("هالملف مو {need}، تجاهلته.");
                self.spawn(ctx, Some(item.message_id), |_, _| async move { user(text) });
                continue;
            }
            if s.count >= limit {
                if !std::mem::replace(&mut s.full, true) {
                    let text = format!("وصلنا للحد الأقصى ({limit} ملف). الباقي ما رح يتعالج.");
                    self.spawn(ctx, None, |_, _| async move { user(text) });
                }
                continue;
            }
            s.count += 1;
            if s.mode == Mode::Zip {
                s.items.push(item);
            } else {
                let (video, opts, warned) = (s.mode == Mode::Video, s.opts.clone(), s.warned.clone());
                self.spawn(ctx, Some(item.message_id), move |app, ctx| async move {
                    app.render(&ctx, video, &opts, &warned, item).await
                });
            }
        }
    }

    // ---------- الشغل ----------
    async fn download(&self, item: &Item, dst: &Path) -> Result<()> {
        if item.size > CONFIG.max_download_mb * MB {
            return user(format!("«{}» أكبر من الحد المسموح ({}MB).", item.name, CONFIG.max_download_mb));
        }
        let file = match retry(|| self.bot.get_file(item.file_id.clone())).await {
            Err(e) if e.to_string().to_lowercase().contains("too big") => {
                return user(format!("«{}» أكبر من الحد يلي بيسمح فيه تلجرام للبوتات (20MB).", item.name));
            }
            other => other?,
        };
        if CONFIG.bot_api_local && Path::new(&file.path).is_absolute() {
            tokio::fs::copy(&file.path, dst).await?; // السيرفر المحلي بيعطينا مسار الملف مباشرة
            return Ok(());
        }
        let mut out = tokio::fs::File::create(dst).await?;
        self.bot.download_file(&file.path, &mut out).await?;
        tokio::io::AsyncWriteExt::flush(&mut out).await?;
        Ok(())
    }

    async fn set_template(self: &Arc<Self>, ctx: &Ctx, item: Item) -> Result<()> {
        let lower = item.name.to_lowercase();
        if !lower.ends_with(".ai") && !lower.ends_with(".pdf") {
            return user("القالب لازم يكون ملف .ai (ابعته كـ File مو كصورة).");
        }
        let old = self.store.get_template(ctx.chat.0)?;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = self.templates_dir.join(format!("t{}_{}_{nanos}.ai", ctx.chat.0, ctx.msg.0));
        let load = async {
            self.download(&item, &path).await?;
            Template::load(path.clone(), item.name.clone()).await
        };
        let (t, opaque) = match load.await {
            Ok(loaded) => loaded,
            Err(e) => {
                self.remove_template_files(&path);
                return Err(e);
            }
        };
        self.store.set_template(ctx.chat.0, &t)?;
        if let Some(old) = old {
            let app = self.clone(); // منترك مهلة للصور يلي عم تتعالج عالقالب القديم
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(CONFIG.video_timeout_sec)).await;
                app.remove_template_files(&old.path);
            });
        }
        let sizes: Vec<_> = t.pages.iter().take(10).map(|(w, h)| format!("{w:.0}×{h:.0}")).collect();
        let mut text = format!(
            "انحفظ القالب ✅ {}\nالآرتبوردات ({}): {}\nهلأ ابعت /photo أو /video",
            item.name,
            t.pages.len(),
            sizes.join("، ")
        );
        if opaque {
            text += "\n\n⚠️ القالب ما فيه أي شفافية، يعني رح يغطي الصورة كلها. احذف الخلفية من إليستريتور وارجع ابعته.";
        }
        self.say(ctx, &text).await;
        Ok(())
    }

    fn remove_template_files(&self, path: &Path) {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let Ok(dir) = std::fs::read_dir(&self.templates_dir) else { return };
        for f in dir.flatten().filter(|f| f.file_name().to_string_lossy().starts_with(&*stem)) {
            std::fs::remove_file(f.path()).ok();
        }
    }

    async fn render(&self, ctx: &Ctx, video: bool, opts: &Options, warned: &AtomicBool, item: Item) -> Result<()> {
        let _slot = if video { &self.video_slots } else { &self.image_slots }.acquire().await?;
        let Some(template) = self.store.get_template(ctx.chat.0)? else { return user(NO_TEMPLATE) };
        let work = tempfile::Builder::new().prefix("tgbot_").tempdir()?;
        let src = work.path().join("input");
        let name = media::safe_name(&item.name, "file");
        let stem = Path::new(&name).file_stem().unwrap_or_default().to_string_lossy();
        let dst = work.path().join(format!("{stem}_out.{}", if video { "mp4" } else { "jpg" }));

        let action = if video { ChatAction::UploadVideo } else { ChatAction::UploadPhoto };
        let mut typing = self.bot.send_chat_action(ctx.chat, action);
        typing.message_thread_id = ctx.thread;
        typing.await.ok();

        self.download(&item, &src).await?;
        let (size, mismatch) = if video {
            media::process_video(&src, &dst, &template, opts).await?
        } else {
            ((0, 0), media::process_image(src, dst.clone(), &template, opts).await?)
        };
        if tokio::fs::metadata(&dst).await?.len() > CONFIG.max_upload_mb * MB {
            return user(format!("النتيجة أكبر من حد الرفع ({}MB). جرّب قياس أصغر.", CONFIG.max_upload_mb));
        }
        let file = || InputFile::file(&dst);
        let reply = reply_to(item.message_id);
        if video {
            retry(|| {
                let mut r = self.bot.send_video(ctx.chat, file()).reply_parameters(reply.clone());
                r.message_thread_id = ctx.thread;
                r.width(size.0).height(size.1).supports_streaming(true)
            })
            .await?;
        } else if CONFIG.send_as_photo {
            retry(|| {
                let mut r = self.bot.send_photo(ctx.chat, file()).reply_parameters(reply.clone());
                r.message_thread_id = ctx.thread;
                r
            })
            .await?;
        } else {
            retry(|| {
                let mut r = self.bot.send_document(ctx.chat, file()).reply_parameters(reply.clone());
                r.message_thread_id = ctx.thread;
                r.disable_content_type_detection(true)
            })
            .await?;
        }
        if mismatch && !warned.swap(true, Ordering::Relaxed) {
            self.say(
                ctx,
                "ℹ️ نسبة القالب مختلفة عن القياس المطلوب، فحطيته بالنص بدون ما اشوّهه. \
                 ضيف stretch إذا بدك يعبّي القياس، أو اعمل آرتبورد بنفس النسبة.",
            )
            .await;
        }
        Ok(())
    }

    async fn make_zip(&self, ctx: &Ctx, s: Session) -> Result<()> {
        if s.items.is_empty() {
            return user("ما بعتلي ولا ملف لاضغطه.");
        }
        if s.items.iter().map(|i| i.size).sum::<u64>() > CONFIG.max_zip_total_mb * MB {
            return user(format!("مجموع الملفات أكبر من {}MB.", CONFIG.max_zip_total_mb));
        }
        self.say(ctx, &format!("عم اضغط {} ملف… ⏳", s.items.len())).await;
        let _slot = self.zip_slots.acquire().await?;
        let work = tempfile::Builder::new().prefix("tgbot_").tempdir()?;
        let (mut files, mut skipped) = (Vec::new(), Vec::new());
        for (n, item) in s.items.iter().enumerate() {
            let dst = work.path().join(format!("in_{n}"));
            match self.download(item, &dst).await {
                Ok(()) => files.push((dst, media::safe_name(&item.name, &format!("file_{}", n + 1)))),
                Err(Error::User(_)) => skipped.push(item.name.clone()),
                Err(e) => return Err(e),
            }
        }
        if !files.is_empty() {
            let out_dir = work.path().join("out");
            std::fs::create_dir(&out_dir)?;
            let zips = tokio::task::spawn_blocking(move || media::build_zips(&files, &out_dir, &s.name)).await??;
            for zip in zips {
                retry(|| {
                    let mut r = self.bot.send_document(ctx.chat, InputFile::file(&zip)).reply_parameters(reply_to(ctx.msg));
                    r.message_thread_id = ctx.thread;
                    r
                })
                .await?;
            }
        }
        if !skipped.is_empty() {
            let text =
                format!("⚠️ ما دخلوا بالضغط لأنهم أكبر من {}MB:\n{}", CONFIG.max_download_mb, skipped.join("\n"));
            self.say(ctx, &text.chars().take(4000).collect::<String>()).await;
        }
        Ok(())
    }

    // ---------- التذكيرات ----------
    async fn remind(&self, ctx: &Ctx, m: &Message, args: &str) -> Result<()> {
        if args.is_empty() {
            return user(REMIND_HELP);
        }
        let when = parse_when(args, Utc::now().with_timezone(&CONFIG.timezone))?;
        // بالـ topics كل رسالة بتبين كأنها رد على رسالة فتح الـ topic
        let reply = m.reply_to_message().filter(|r| r.forum_topic_created().is_none()).map(|r| r.id.0);
        if when.text.is_empty() && reply.is_none() {
            return user("بشو ذكّرك؟ اكتب النص بعد الموعد، أو رد على رسالة.");
        }
        if when.text.chars().count() > 3000 {
            return user("نص التذكير طويل كتير (الحد 3000 حرف).");
        }
        let thread = ctx.thread.map(|t| t.0 .0);
        let id = self.store.add_reminder(ctx.chat.0, thread, ctx.user, &ctx.user_name, &when, reply)?;
        let due = when.due.format("%Y-%m-%d %H:%M");
        self.say(ctx, &format!("تمام ⏰ رح ذكّرك {due}{}\nرقم التذكير: #{id}", repeat_label(when.repeat))).await;
        Ok(())
    }

    async fn reminder_loop(self: Arc<Self>) {
        loop {
            let work = async {
                for r in self.store.due_reminders(unix_now())? {
                    self.fire(&r).await?;
                }
                Ok(())
            };
            if let Err(Error::User(e) | Error::Other(e)) = work.await {
                log::error!("reminder loop: {e}");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn fire(&self, r: &Reminder) -> Result<()> {
        use teloxide::utils::html::escape;
        let mut text = format!("⏰ تذكير <a href=\"tg://user?id={}\">{}</a>", r.user_id, escape(&r.user_name));
        if !r.text.is_empty() {
            text += &format!("\n{}", escape(&r.text));
        }
        if unix_now() - r.due > 120 {
            text += &format!("\n(تأخر: كان موعده {})", r.due_local().format("%Y-%m-%d %H:%M"));
        }
        let send = || {
            let mut m = self.bot.send_message(ChatId(r.chat_id), &text).parse_mode(ParseMode::Html);
            m.message_thread_id = r.thread_id.map(|t| ThreadId(MessageId(t)));
            m.reply_parameters = r.reply_id.map(|id| reply_to(MessageId(id)));
            m
        };
        match retry(send).await {
            Ok(_) => {}
            // بينبعت بالدورة الجاية
            Err(RequestError::MigrateToChatId(new)) => return self.store.migrate_chat(r.chat_id, new.0),
            Err(e) if is_permanent(&e) => log::warn!("reminder {} undeliverable: {e}", r.id),
            Err(e) => {
                log::warn!("reminder {} will retry: {e}", r.id); // شبكة أو سيرفر
                return self.store.retry_later(r, unix_now());
            }
        }
        self.store.finish_reminder(r, Utc::now().with_timezone(&CONFIG.timezone))
    }
}

/// البوت محظور أو المحادثة انحذفت: ما في فايدة من إعادة المحاولة.
fn is_permanent(e: &RequestError) -> bool {
    match e {
        RequestError::Api(ApiError::Unknown(s)) => s.starts_with("Bad Request") || s.starts_with("Forbidden"),
        RequestError::Api(_) => true,
        _ => false,
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    if CONFIG.bot_token.is_empty() {
        fail("حط BOT_TOKEN بملف .env");
    }
    for (tool, arg) in
        [("pdftocairo", "-v"), ("pdfinfo", "-v"), ("pdftotext", "-v"), ("ffmpeg", "-version"), ("ffprobe", "-version")]
    {
        if std::process::Command::new(tool).arg(arg).output().is_err() {
            fail(&format!("{tool} مو منصّب. لازم poppler-utils و ffmpeg (شوف README)."));
        }
    }
    let client = teloxide::net::default_reqwest_settings()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(900)) // وقت كافي لرفع الملفات الكبيرة
        .build()
        .expect("http client");
    let mut bot = Bot::with_client(&CONFIG.bot_token, client);
    if !CONFIG.bot_api_url.is_empty() {
        bot = bot.set_api_url(CONFIG.bot_api_url.parse().unwrap_or_else(|_| fail("BOT_API_URL مو صحيح")));
    }
    let me: Me = bot.get_me().await.unwrap_or_else(|e| fail(&format!("ما قدرت اتصل بتلجرام: {e}")));
    let commands = [
        ("photo", "ركّب القالب على صور"),
        ("video", "ركّب القالب على فيديو"),
        ("template", "ابعت أو غيّر القالب .ai"),
        ("zip", "اضغط ملفات"),
        ("remind", "تذكير جديد"),
        ("reminders", "تذكيراتي"),
        ("delremind", "احذف تذكير"),
        ("done", "خلصت إرسال"),
        ("cancel", "إلغاء"),
        ("help", "مساعدة"),
    ];
    if let Err(e) = bot.set_my_commands(commands.map(|(c, d)| BotCommand::new(c, d))).await {
        log::warn!("set_my_commands: {e}");
    }
    if !me.can_read_all_group_messages {
        log::warn!("Privacy mode مفعّل: بالمجموعات ما رح اشوف كل الصور. طفّيه من @BotFather ← /setprivacy");
    }
    let app = match App::new(bot.clone(), me.username().to_owned()) {
        Ok(app) => Arc::new(app),
        Err(Error::User(e) | Error::Other(e)) => fail(&e),
    };
    tokio::spawn(app.clone().reminder_loop());

    #[cfg(unix)]
    tokio::spawn(async {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            term.recv().await; // docker stop
            std::process::exit(0);
        }
    });

    log::info!("@{} شغّال", me.username());
    let handler = Update::filter_message().endpoint(move |m: Message| {
        let app = app.clone();
        async move {
            app.on_message(m).await;
            Ok::<(), std::convert::Infallible>(())
        }
    });
    Dispatcher::builder(bot, handler).enable_ctrlc_handler().build().dispatch().await;
}
