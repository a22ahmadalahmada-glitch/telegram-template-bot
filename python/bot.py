"""بوت تلجرام: قالب .ai على الصور والفيديو + تذكيرات + ضغط ملفات."""
import asyncio
import html
import logging
import shutil
import tempfile
import time
import uuid
from collections import OrderedDict
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path

from aiogram import Bot, Dispatcher
from aiogram.client.session.aiohttp import AiohttpSession
from aiogram.client.telegram import PRODUCTION, TelegramAPIServer
from aiogram.exceptions import (TelegramAPIError, TelegramBadRequest, TelegramForbiddenError,
                                TelegramMigrateToChat, TelegramRetryAfter)
from aiogram.types import BotCommand, FSInputFile, Message, ReplyParameters

import config
import media
from media import Options, UserError
from storage import REMIND_HELP, REPEAT_LABEL, Storage, parse_when

log = logging.getLogger("bot")
MB = 1024 * 1024

HELP = """أهلين! هي أوامري:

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
وفيك ترد على صورة أو ألبوم بنفس الطريقة."""


@dataclass
class Item:
    kind: str  # photo | video | file
    file_id: str
    size: int
    name: str
    message_id: int


@dataclass
class Session:
    mode: str  # photo | video | zip | template
    opts: Options = field(default_factory=Options)
    items: list[Item] = field(default_factory=list)
    count: int = 0
    name: str = "files"
    warned: bool = False  # تنبيه اختلاف القياس مرة وحدة بالجلسة
    full: bool = False
    touched: float = field(default_factory=time.monotonic)


def extract_item(m: Message) -> Item | None:
    mid = m.message_id
    if m.photo:
        p = m.photo[-1]
        return Item("photo", p.file_id, p.file_size or 0, f"photo_{mid}.jpg", mid)
    if m.video:
        return Item("video", m.video.file_id, m.video.file_size or 0, m.video.file_name or f"video_{mid}.mp4", mid)
    if m.animation:
        return Item("video", m.animation.file_id, m.animation.file_size or 0,
                    m.animation.file_name or f"animation_{mid}.mp4", mid)
    if m.document:
        d = m.document
        mime = d.mime_type or ""
        kind = "photo" if mime in ("image/jpeg", "image/png", "image/webp", "image/bmp", "image/tiff") else \
            "video" if mime.startswith("video/") else "file"
        return Item(kind, d.file_id, d.file_size or 0, d.file_name or f"file_{mid}", mid)
    if m.audio:
        return Item("file", m.audio.file_id, m.audio.file_size or 0, m.audio.file_name or f"audio_{mid}.mp3", mid)
    if m.voice:
        return Item("file", m.voice.file_id, m.voice.file_size or 0, f"voice_{mid}.ogg", mid)
    if m.video_note:
        return Item("video", m.video_note.file_id, m.video_note.file_size or 0, f"video_note_{mid}.mp4", mid)
    return None


def parse_command(text: str, username: str) -> tuple[str, str, bool] | None:
    """بيرجّع (الأمر، الباقي، هل في تاغ للبوت). بيفهم /photo@bot و @bot /photo."""
    tag = f"@{username}".lower()
    tagged = False
    parts = text.split(maxsplit=1)
    if parts and parts[0].lower() == tag:
        tagged = True
        parts = parts[1].split(maxsplit=1) if len(parts) > 1 else []
    if not parts or not parts[0].startswith("/"):
        return ("help", "", True) if tagged else None
    cmd, at, target = parts[0][1:].partition("@")
    if at:
        if target.lower() != username.lower():
            return None  # الأمر لبوت تاني
        tagged = True
    args = parts[1] if len(parts) > 1 else ""
    if args.lower().split()[:1] == [tag]:  # /photo @bot story
        tagged = True
        args = args.split(maxsplit=1)[1] if len(args.split(maxsplit=1)) > 1 else ""
    return cmd.lower(), args.strip(), tagged


class App:
    def __init__(self, bot: Bot, username: str):
        self.bot = bot
        self.username = username
        config.DATA_DIR.mkdir(parents=True, exist_ok=True)
        self.templates_dir = config.DATA_DIR / "templates"
        self.templates_dir.mkdir(exist_ok=True)
        self.store = Storage(config.DATA_DIR / "bot.db")
        self.sessions: dict[tuple[int, int], Session] = {}
        self.albums: OrderedDict[tuple[int, str], list[Item]] = OrderedDict()
        self.image_slots = asyncio.Semaphore(config.MAX_CONCURRENT_IMAGES)
        self.video_slots = asyncio.Semaphore(config.MAX_CONCURRENT_VIDEOS)
        self.zip_slots = asyncio.Semaphore(1)

    # ---------- استقبال الرسائل ----------
    async def on_message(self, m: Message) -> None:
        try:
            await self.route(m)
        except UserError as e:
            await self.say(m, str(e))
        except TelegramForbiddenError:
            log.info("chat %s blocked the bot", m.chat.id)
        except Exception:
            log.exception("failed on message %s in chat %s", m.message_id, m.chat.id)
            await self.say(m, "صار خطأ غير متوقع، جرّب مرة تانية.")

    async def say(self, m: Message, text: str, reply_to: int | None = None) -> None:
        try:
            await self.bot.send_message(
                m.chat.id, text, message_thread_id=self.thread(m),
                reply_parameters=ReplyParameters(message_id=reply_to or m.message_id,
                                                 allow_sending_without_reply=True))
        except TelegramAPIError as e:
            log.warning("could not send to %s: %s", m.chat.id, e)

    @staticmethod
    def thread(m: Message) -> int | None:
        return m.message_thread_id if m.is_topic_message else None

    async def route(self, m: Message) -> None:
        # مهم: ما في await قبل فتح الجلسة، لحتى باقي صور الألبوم تلاقيها مفتوحة.
        if m.migrate_to_chat_id:
            self.store.migrate_chat(m.chat.id, m.migrate_to_chat_id)
            return
        if not m.from_user or (m.from_user.is_bot and not m.sender_chat):
            return
        private = m.chat.type == "private"
        parsed = parse_command(m.text or m.caption or "", self.username)
        allowed = config.ALLOWED_IDS
        if allowed and m.chat.id not in allowed and m.from_user.id not in allowed:
            if private or (parsed and parsed[2]):
                await self.say(m, f"ما عندك صلاحية تستعمل البوت.\nرقمك: {m.from_user.id}\nرقم المحادثة: {m.chat.id}")
            return

        item = extract_item(m)
        first_of_album = True
        if item and m.media_group_id:
            key = (m.chat.id, m.media_group_id)
            first_of_album = key not in self.albums
            self.albums.setdefault(key, []).append(item)
            while len(self.albums) > 500:
                self.albums.popitem(last=False)

        session = self.get_session(m)
        if parsed:
            cmd, args, tagged = parsed
            if private or tagged or (session and cmd in ("done", "cancel")):
                await self.command(m, cmd, args, item, session)
                return
        if not item:
            return
        if session:
            await self.feed(m, session, [item])
        elif private:
            if item.name.lower().endswith(".ai"):
                await self.set_template(m, item)
            elif first_of_album:
                await self.say(m, "شو بدك اعمل فيها؟ ابعت /photo أو /video أو /zip بالأول، وبعدين الملفات.")

    def get_session(self, m: Message) -> Session | None:
        key = (m.chat.id, m.from_user.id)
        s = self.sessions.get(key)
        if s and time.monotonic() - s.touched > config.SESSION_TIMEOUT_MIN * 60:
            del self.sessions[key]
            return None
        if s:
            s.touched = time.monotonic()
        return s

    def album_or_item(self, m: Message, item: Item) -> list[Item]:
        if m.media_group_id:
            return list(self.albums.get((m.chat.id, m.media_group_id), [item]))
        return [item]

    async def command(self, m: Message, cmd: str, args: str, item: Item | None, session: Session | None) -> None:
        key = (m.chat.id, m.from_user.id)
        # الملفات المرفقة بالأمر نفسه، أو بالرسالة يلي رد عليها
        own = self.album_or_item(m, item) if item else []
        reply = m.reply_to_message
        reply_item = extract_item(reply) if reply else None
        replied = self.album_or_item(reply, reply_item) if reply_item else []

        if cmd in ("start", "help"):
            await self.say(m, HELP.replace("{username}", self.username))

        elif cmd == "template":
            if own or replied:
                await self.set_template(m, (own or replied)[0])
                return
            self.sessions[key] = Session("template")
            current = self.store.get_template(m.chat.id)
            now = f"القالب الحالي: {current.name}\n" if current else ""
            await self.say(m, now + "ابعت ملف القالب .ai (محفوظ مع «Create PDF Compatible File»).")

        elif cmd in ("photo", "video"):
            opts = media.parse_options(args)
            if not self.store.get_template(m.chat.id):
                raise UserError("ما في قالب لهالمحادثة لسا. ابعت /template بالأول.")
            new = Session(cmd, opts)
            if replied:  # رد على صورة: منعالجها ومنخلص
                await self.feed(m, new, replied)
                return
            self.sessions[key] = new
            if own:
                await self.feed(m, new, own)
            else:
                what = "الصور" if cmd == "photo" else "الفيديو"
                await self.say(m, f"تمام، ابعت {what} هلأ. لما تخلص ابعت /done")

        elif cmd == "zip":
            name = media.safe_name(args.replace("\n", " "), "files")[:60]
            name = name[:-4] if name.lower().endswith(".zip") else name
            new = Session("zip", name=name or "files")
            if replied:
                await self.feed(m, new, replied)
                await self.make_zip(m, new)
                return
            self.sessions[key] = new
            if own:
                await self.feed(m, new, own)
            await self.say(m, "ابعت الملفات يلي بدك تضغطها، ولما تخلص ابعت /done")

        elif cmd == "done":
            if not session:
                raise UserError("ما في شي مفتوح لسكّره.")
            self.sessions.pop(key, None)
            if session.mode == "zip":
                await self.make_zip(m, session)
            else:
                await self.say(m, "تمام ✅ إذا في شي لسا عم يتعالج رح يوصلك.")

        elif cmd == "cancel":
            self.sessions.pop(key, None)
            await self.say(m, "تم الإلغاء.")

        elif cmd == "remind":
            await self.remind(m, args)

        elif cmd == "reminders":
            rows = self.store.list_reminders(m.chat.id, m.from_user.id)
            lines = []
            for r in rows:
                when = datetime.fromtimestamp(r["due"], config.TIMEZONE).strftime("%Y-%m-%d %H:%M")
                text = r["text"].replace("\n", " ")[:50] or "رسالة"
                lines.append(f"#{r['id']} – {when}{REPEAT_LABEL[r['repeat']]} – {text}")
            await self.say(m, "\n".join(lines)[:4000] if lines else "ما عندك تذكيرات هون.")

        elif cmd == "delremind":
            rid = args.translate(media.ARABIC_DIGITS).lstrip("#")
            if not (rid.isascii() and rid.isdigit() and len(rid) < 16):
                raise UserError("اكتب رقم التذكير، مثال: /delremind 3")
            ok = self.store.delete_reminder(int(rid), m.chat.id, m.from_user.id)
            await self.say(m, "انحذف ✅" if ok else "ما لقيت تذكير إلك بهالرقم.")

        elif m.chat.type == "private":
            await self.say(m, "ما بعرف هالأمر. جرّب /help")

    async def feed(self, m: Message, s: Session, items: list[Item]) -> None:
        """بيوزّع الملفات حسب وضع الجلسة."""
        if s.mode == "template":
            self.sessions.pop((m.chat.id, m.from_user.id), None)
            await self.set_template(m, items[0])
            return
        limit = config.MAX_ZIP_FILES if s.mode == "zip" else config.MAX_ITEMS_PER_SESSION
        jobs = []
        for item in items:
            if s.mode != "zip" and item.kind != s.mode:
                need = "صورة" if s.mode == "photo" else "فيديو"
                jobs.append(self.say(m, f"هالملف مو {need}، تجاهلته.", item.message_id))
                continue
            if s.count >= limit:
                if not s.full:
                    s.full = True
                    jobs.append(self.say(m, f"وصلنا للحد الأقصى ({limit} ملف). الباقي ما رح يتعالج."))
                continue
            s.count += 1
            if s.mode == "zip":
                s.items.append(item)
            else:
                jobs.append(self.render(m, s, item))
        await asyncio.gather(*jobs)

    # ---------- الشغل ----------
    async def download(self, item: Item, dst: Path) -> None:
        if item.size > config.MAX_DOWNLOAD_MB * MB:
            raise UserError(f"«{item.name}» أكبر من الحد المسموح ({config.MAX_DOWNLOAD_MB}MB).")
        try:
            await self.bot.download(item.file_id, dst, timeout=900)
        except TelegramBadRequest as e:
            if "too big" in str(e).lower():
                raise UserError(f"«{item.name}» أكبر من الحد يلي بيسمح فيه تلجرام للبوتات (20MB).")
            raise

    async def set_template(self, m: Message, item: Item) -> None:
        if not item.name.lower().endswith((".ai", ".pdf")):
            raise UserError("القالب لازم يكون ملف .ai (ابعته كـ File مو كصورة).")
        old = self.store.get_template(m.chat.id)
        path = self.templates_dir / f"{uuid.uuid4().hex}.ai"
        try:
            await self.download(item, path)
            t, opaque = await asyncio.to_thread(media.load_template, path, item.name)
        except BaseException:
            self.remove_template_files(path)
            raise
        self.store.set_template(m.chat.id, t)
        if old:  # منترك مهلة للصور يلي عم تتعالج عالقالب القديم
            asyncio.get_running_loop().call_later(config.VIDEO_TIMEOUT_SEC, self.remove_template_files, old.path)
        sizes = "، ".join(f"{w:.0f}×{h:.0f}" for w, h in t.pages[:10])
        text = f"انحفظ القالب ✅ {item.name}\nالآرتبوردات ({len(t.pages)}): {sizes}\nهلأ ابعت /photo أو /video"
        if opaque:
            text += "\n\n⚠️ القالب ما فيه أي شفافية، يعني رح يغطي الصورة كلها. احذف الخلفية من إليستريتور وارجع ابعته."
        await self.say(m, text)

    def remove_template_files(self, path: Path) -> None:
        for f in self.templates_dir.glob(f"{path.stem}*"):
            f.unlink(missing_ok=True)

    async def render(self, m: Message, s: Session, item: Item) -> None:
        video = s.mode == "video"
        async with (self.video_slots if video else self.image_slots):
            template = self.store.get_template(m.chat.id)
            work = Path(tempfile.mkdtemp(prefix="tgbot_"))
            try:
                if not template:
                    raise UserError("ما في قالب لهالمحادثة لسا. ابعت /template بالأول.")
                src = work / "input"
                stem = Path(media.safe_name(item.name, "file")).stem
                dst = work / f"{stem}_out.{'mp4' if video else 'jpg'}"
                reply = ReplyParameters(message_id=item.message_id, allow_sending_without_reply=True)
                target = dict(chat_id=m.chat.id, message_thread_id=self.thread(m), reply_parameters=reply)
                await self.bot.send_chat_action(m.chat.id, "upload_video" if video else "upload_photo",
                                                message_thread_id=self.thread(m))
                await self.download(item, src)
                if video:
                    (w, h), mismatch = await asyncio.to_thread(media.process_video, src, dst, template, s.opts)
                else:
                    mismatch = await asyncio.to_thread(media.process_image, src, dst, template, s.opts)
                if dst.stat().st_size > config.MAX_UPLOAD_MB * MB:
                    raise UserError(f"النتيجة أكبر من حد الرفع ({config.MAX_UPLOAD_MB}MB). جرّب قياس أصغر.")
                file = FSInputFile(dst)
                if video:
                    await self.bot.send_video(video=file, width=w, height=h, supports_streaming=True, **target)
                elif config.SEND_AS_PHOTO:
                    await self.bot.send_photo(photo=file, **target)
                else:
                    await self.bot.send_document(document=file, disable_content_type_detection=True, **target)
                if mismatch and not s.warned:
                    s.warned = True
                    await self.say(m, "ℹ️ نسبة القالب مختلفة عن القياس المطلوب، فحطيته بالنص بدون ما اشوّهه. "
                                      "ضيف stretch إذا بدك يعبّي القياس، أو اعمل آرتبورد بنفس النسبة.")
            except UserError as e:
                await self.say(m, str(e), item.message_id)
            except TelegramForbiddenError:
                log.info("chat %s blocked the bot", m.chat.id)
            except Exception:
                log.exception("render failed in chat %s", m.chat.id)
                await self.say(m, "ما قدرت اعالج هالملف.", item.message_id)
            finally:
                shutil.rmtree(work, ignore_errors=True)

    async def make_zip(self, m: Message, s: Session) -> None:
        if not s.items:
            raise UserError("ما بعتلي ولا ملف لاضغطه.")
        if sum(i.size for i in s.items) > config.MAX_ZIP_TOTAL_MB * MB:
            raise UserError(f"مجموع الملفات أكبر من {config.MAX_ZIP_TOTAL_MB}MB.")
        await self.say(m, f"عم اضغط {len(s.items)} ملف… ⏳")
        async with self.zip_slots:
            work = Path(tempfile.mkdtemp(prefix="tgbot_"))
            try:
                files, skipped = [], []
                for n, item in enumerate(s.items):
                    dst = work / f"in_{n}"
                    try:
                        await self.download(item, dst)
                        files.append((dst, media.safe_name(item.name, f"file_{n + 1}")))
                    except UserError:
                        skipped.append(item.name)
                if files:
                    out_dir = work / "out"
                    out_dir.mkdir()
                    for z in await asyncio.to_thread(media.build_zips, files, out_dir, s.name):
                        await self.bot.send_document(
                            m.chat.id, FSInputFile(z), message_thread_id=self.thread(m),
                            reply_parameters=ReplyParameters(message_id=m.message_id,
                                                             allow_sending_without_reply=True))
                if skipped:
                    await self.say(m, (f"⚠️ ما دخلوا بالضغط لأنهم أكبر من {config.MAX_DOWNLOAD_MB}MB:\n"
                                       + "\n".join(skipped))[:4000])
            finally:
                shutil.rmtree(work, ignore_errors=True)

    # ---------- التذكيرات ----------
    async def remind(self, m: Message, args: str) -> None:
        if not args:
            raise UserError(REMIND_HELP)
        when = parse_when(args, datetime.now(config.TIMEZONE))
        # بالـ topics كل رسالة بتبين كأنها رد على رسالة فتح الـ topic
        reply = m.reply_to_message
        reply_id = reply.message_id if reply and not reply.forum_topic_created else None
        if not when.text and not reply_id:
            raise UserError("بشو ذكّرك؟ اكتب النص بعد الموعد، أو رد على رسالة.")
        if len(when.text) > 3000:
            raise UserError("نص التذكير طويل كتير (الحد 3000 حرف).")
        rid = self.store.add_reminder(m.chat.id, self.thread(m), m.from_user.id, m.from_user.full_name,
                                      when, reply_id)
        await self.say(m, f"تمام ⏰ رح ذكّرك {when.due:%Y-%m-%d %H:%M}{REPEAT_LABEL[when.repeat]}\n"
                          f"رقم التذكير: #{rid}")

    async def reminder_loop(self) -> None:
        while True:
            try:
                for r in self.store.due_reminders(int(time.time())):
                    await self.fire(r)
            except Exception:
                log.exception("reminder loop error")
            await asyncio.sleep(1)

    async def fire(self, r) -> None:
        name = html.escape(r["user_name"])
        text = f'⏰ تذكير <a href="tg://user?id={r["user_id"]}">{name}</a>'
        if r["text"]:
            text += "\n" + html.escape(r["text"])
        late = int(time.time()) - r["due"]
        if late > 120:
            due = datetime.fromtimestamp(r["due"], config.TIMEZONE)
            text += f"\n(تأخر: كان موعده {due:%Y-%m-%d %H:%M})"
        reply = ReplyParameters(message_id=r["reply_id"], allow_sending_without_reply=True) if r["reply_id"] else None
        try:
            await self.bot.send_message(r["chat_id"], text, parse_mode="HTML", reply_parameters=reply,
                                        message_thread_id=r["thread_id"])
        except TelegramMigrateToChat as e:
            self.store.migrate_chat(r["chat_id"], e.migrate_to_chat_id)
            return  # بينبعت بالدورة الجاية
        except (TelegramForbiddenError, TelegramBadRequest) as e:
            log.warning("reminder %s undeliverable: %s", r["id"], e)
        except Exception as e:  # شبكة أو سيرفر: منعيد المحاولة
            log.warning("reminder %s will retry: %s", r["id"], e)
            self.store.retry_later(r, int(time.time()))
            return
        self.store.finish_reminder(r, datetime.now(config.TIMEZONE))


async def retry_on_flood(make_request, bot, method):
    """تلجرام بيقول «استنى» لما نبعت كتير بسرعة، فمنستنى ومنعيد."""
    for _ in range(5):
        try:
            return await make_request(bot, method)
        except TelegramRetryAfter as e:
            await asyncio.sleep(e.retry_after + 1)
    return await make_request(bot, method)


async def main() -> None:
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(name)s: %(message)s")
    if not config.BOT_TOKEN:
        raise SystemExit("حط BOT_TOKEN بملف .env")
    for tool in ("pdftocairo", "pdfinfo", "pdftotext", "ffmpeg", "ffprobe"):
        if not shutil.which(tool):
            raise SystemExit(f"{tool} مو منصّب. لازم poppler-utils و ffmpeg (شوف README).")
    api = TelegramAPIServer.from_base(config.BOT_API_URL, is_local=config.BOT_API_LOCAL) \
        if config.BOT_API_URL else PRODUCTION
    session = AiohttpSession(api=api, timeout=900)  # وقت كافي لرفع الملفات الكبيرة
    session.middleware(retry_on_flood)
    bot = Bot(config.BOT_TOKEN, session=session)
    me = await bot.get_me()
    app = App(bot, me.username)
    await bot.set_my_commands([
        BotCommand(command="photo", description="ركّب القالب على صور"),
        BotCommand(command="video", description="ركّب القالب على فيديو"),
        BotCommand(command="template", description="ابعت أو غيّر القالب .ai"),
        BotCommand(command="zip", description="اضغط ملفات"),
        BotCommand(command="remind", description="تذكير جديد"),
        BotCommand(command="reminders", description="تذكيراتي"),
        BotCommand(command="delremind", description="احذف تذكير"),
        BotCommand(command="done", description="خلصت إرسال"),
        BotCommand(command="cancel", description="إلغاء"),
        BotCommand(command="help", description="مساعدة"),
    ])
    if not me.can_read_all_group_messages:
        log.warning("Privacy mode مفعّل: بالمجموعات ما رح اشوف كل الصور. طفّيه من @BotFather ← /setprivacy")
    reminders = asyncio.create_task(app.reminder_loop())
    dp = Dispatcher()
    dp.message.register(app.on_message)
    try:
        await dp.start_polling(bot, allowed_updates=["message"])
    finally:
        reminders.cancel()


if __name__ == "__main__":
    asyncio.run(main())
