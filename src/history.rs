//! Local journal. Sessions and reusable tips are scoped to one JetKVM URL.
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::{collections::VecDeque, env, fs::DirBuilder, os::unix::fs::DirBuilderExt, path::PathBuf};
use time::{OffsetDateTime, UtcOffset};

pub type Entry = (OffsetDateTime, String);
pub type Items = Vec<(i64, String)>;

// Use the local offset at the event's instant, including past DST changes.
// SQLite and the planner still use the original timestamps and messages.
fn event_text((timestamp, line): &Entry) -> String {
    let (time, suffix) = match UtcOffset::local_offset_at(*timestamp) {
        Ok(offset) => (timestamp.to_offset(offset), ""),
        Err(_) => (timestamp.to_offset(UtcOffset::UTC), " UTC"),
    };
    let (h, m, s, ms) = time.to_hms_milli();
    format!("{h:02}:{m:02}:{s:02}.{ms:03}{suffix}  {line}")
}

pub struct History {
    pub(crate) db: Connection,
    target: String,
    pub session: i64,
}

impl History {
    pub fn open(target: &str) -> Result<Self> {
        let dir = env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .context("No state directory")?
            .join("jetkvm-remote");
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        Self::init(Connection::open(dir.join("history.sqlite3"))?, target)
    }

    pub(crate) fn init(db: Connection, target: &str) -> Result<Self> {
        db.execute_batch("PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS playback(target TEXT PRIMARY KEY,volume INTEGER NOT NULL CHECK(volume BETWEEN 0 AND 100));
            CREATE TABLE IF NOT EXISTS sessions(id INTEGER PRIMARY KEY,target TEXT NOT NULL,used INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS events(id INTEGER PRIMARY KEY,session INTEGER NOT NULL,ms INTEGER NOT NULL,line TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS by_session ON events(session,id);
            CREATE TABLE IF NOT EXISTS lessons(id INTEGER PRIMARY KEY,target TEXT NOT NULL,tip TEXT NOT NULL, UNIQUE(target,tip));")?;
        crate::usage::Tracker::init(&db)?;
        let mut h = Self {
            db,
            target: target.into(),
            session: 0,
        };
        match h.sessions()?.first() {
            Some(&(id, _)) => h.session = id,
            None => h.select(0)?,
        }
        Ok(h)
    }

    pub fn volume(&self) -> Result<Option<u8>> {
        Ok(self
            .db
            .query_row(
                "SELECT volume FROM playback WHERE target=?",
                [&self.target],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn save_volume(&self, percent: u8) -> Result<()> {
        self.db.execute(
            "INSERT INTO playback(target,volume) VALUES (?,?) ON CONFLICT(target) DO UPDATE SET volume=excluded.volume",
            params![self.target, percent],
        )?;
        Ok(())
    }

    pub fn sessions(&self) -> Result<Items> {
        let mut q = self.db.prepare("SELECT id,coalesce((SELECT substr(line,6,42) FROM events WHERE session=s.id AND line LIKE 'You: %' ORDER BY id LIMIT 1),'New session') FROM sessions s WHERE target=? ORDER BY used DESC,id DESC")?;
        let rows = q.query_map([&self.target], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn select(&mut self, id: i64) -> Result<()> {
        let now = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1000) as i64;
        self.session = if id == 0 {
            self.db.execute(
                "INSERT INTO sessions(target,used) VALUES (?,?)",
                params![self.target, now],
            )?;
            self.db.last_insert_rowid()
        } else {
            ensure!(
                self.db.execute(
                    "UPDATE sessions SET used=? WHERE id=? AND target=?",
                    params![now, id, self.target]
                )? == 1,
                "Unknown session"
            );
            id
        };
        Ok(())
    }

    pub fn append(&self, (time, line): &Entry) -> Result<()> {
        self.db.execute(
            "INSERT INTO events(session,ms,line) VALUES (?,?,?)",
            params![
                self.session,
                (time.unix_timestamp_nanos() / 1_000_000) as i64,
                line
            ],
        )?;
        Ok(())
    }

    pub fn recent(&self) -> Result<VecDeque<Entry>> {
        let mut q = self
            .db
            .prepare("SELECT ms,line FROM events WHERE session=? ORDER BY id DESC LIMIT 500")?;
        let mut rows = q.query([self.session])?;
        let mut entries = VecDeque::new();
        while let Some(row) = rows.next()? {
            let ms: i64 = row.get(0)?;
            entries.push_front((
                OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000)?,
                row.get(1)?,
            ));
        }
        Ok(entries)
    }

    // Keep task outcomes even when thousands of mouse samples fill the journal.
    pub fn memory(&self) -> Result<Vec<String>> {
        let mut q = self.db.prepare(
            "WITH tasks AS (
                SELECT id,line FROM events WHERE session=?1 AND
                (line LIKE 'You: %' OR line LIKE 'Follow-up: %' OR line LIKE 'Done: %' OR line LIKE 'Blocked: %'
                 OR line LIKE 'Stopped%' OR line LIKE 'Error: %') ORDER BY id DESC LIMIT 24
            ), steps AS (
                SELECT id,line FROM events WHERE session=?1 AND line LIKE 'Step %'
                ORDER BY id DESC LIMIT 12
            ) SELECT substr(line,1,1200) FROM (
                SELECT * FROM tasks UNION ALL SELECT * FROM steps
            ) ORDER BY id DESC",
        )?;
        let rows = q.query_map([self.session], |r| r.get(0))?;
        let mut lines: Vec<String> = rows.collect::<rusqlite::Result<_>>()?;
        lines.reverse();
        Ok(lines)
    }

    pub fn lessons(&self) -> Result<Items> {
        let mut q = self
            .db
            .prepare("SELECT id,tip FROM lessons WHERE target=? ORDER BY id DESC")?;
        let rows = q.query_map([&self.target], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn learn(&self, tip: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO lessons(target,tip) VALUES (?,?)",
            params![self.target, tip],
        )?;
        Ok(())
    }

    pub fn forget(&self, id: i64) -> Result<()> {
        self.db.execute(
            "DELETE FROM lessons WHERE id=? AND target=?",
            params![id, self.target],
        )?;
        Ok(())
    }
}

pub struct Journal {
    pub history: History,
    pub events: VecDeque<String>,
    sessions: Items,
    lessons: Items,
    error: Option<String>,
    tracker: crate::usage::Tracker,
}
impl Journal {
    pub fn new(history: History) -> Self {
        let mut j = Self {
            history,
            events: VecDeque::new(),
            sessions: vec![],
            lessons: vec![],
            error: None,
            tracker: Default::default(),
        };
        j.reload();
        j
    }
    pub fn record(&mut self, entry: Entry) {
        if let Err(e) = self.history.append(&entry) {
            self.error = Some(e.to_string());
        } else if entry.1.starts_with("You: ") {
            self.tracker.begin(self.history.db.last_insert_rowid());
        }
        self.events.push_back(event_text(&entry));
        if self.events.len() > 500 {
            self.events.pop_front();
        }
    }
    pub fn drain(&mut self, job: &mut crate::dexter::Job) {
        while let Ok(call) = job.usage.try_recv() {
            if let Err(e) = self.tracker.add(&self.history.db, call) {
                self.error = Some(e.to_string());
            }
        }
        while let Ok(event) = job.logs.try_recv() {
            self.record(event);
        }
    }
    pub fn learn(&mut self, tip: String) {
        match self.history.learn(&tip) {
            Ok(()) => self.record((OffsetDateTime::now_utc(), format!("Learned: {tip}"))),
            Err(e) => self.error = Some(e.to_string()),
        }
    }
    pub fn reload(&mut self) {
        let data = (|| -> Result<_> {
            self.tracker.load(&self.history.db, self.history.session)?;
            Ok((
                self.history.sessions()?,
                self.history.lessons()?,
                self.history.recent()?,
            ))
        })();
        match data {
            Ok((sessions, lessons, events)) => {
                self.sessions = sessions;
                self.lessons = lessons;
                self.events = events.iter().map(event_text).collect();
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }
    pub fn controls(&mut self, ui: &mut eframe::egui::Ui, running: bool) -> bool {
        use eframe::egui;
        let mut selected = self.history.session;
        ui.strong("Session");
        ui.add_enabled_ui(!running, |ui| {
            ui.horizontal(|ui| {
                let name = self
                    .sessions
                    .iter()
                    .find(|s| s.0 == selected)
                    .map(|s| s.1.as_str())
                    .unwrap_or("Session");
                egui::ComboBox::from_id_salt("session")
                    .selected_text(format!("#{selected} {name}"))
                    .width((ui.available_width() - 55.).max(60.))
                    .truncate()
                    .show_ui(ui, |ui| {
                        for (id, title) in &self.sessions {
                            ui.selectable_value(&mut selected, *id, format!("#{id} {title}"));
                        }
                    });
                if ui.button("New").clicked() {
                    selected = 0;
                }
            });
        });
        self.tracker.show(ui);
        let mut forget = None;
        egui::CollapsingHeader::new(format!("Best practices ({})", self.lessons.len()))
            .id_salt("lessons")
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("tips")
                    .max_height(155.)
                    .show(ui, |ui| {
                        if self.lessons.is_empty() {
                            ui.weak("The agent can save workarounds here after a successful task.");
                        }
                        for (id, tip) in &self.lessons {
                            ui.add(egui::Label::new(tip).wrap());
                            if ui.small_button("Forget").clicked() {
                                forget = Some(*id);
                            }
                        }
                    });
            });
        if let Some(id) = forget {
            match self.history.forget(id) {
                Ok(()) => self.reload(),
                Err(e) => self.error = Some(e.to_string()),
            }
        }
        if let Some(err) = &self.error {
            ui.colored_label(egui::Color32::LIGHT_RED, format!("History: {err}"));
        }
        ui.separator();
        if selected != self.history.session {
            match self.history.select(selected) {
                Ok(()) => {
                    self.reload();
                    return true;
                }
                Err(e) => self.error = Some(e.to_string()),
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn new_and_reloaded_events_use_the_same_local_time() -> Result<()> {
        let mut journal = Journal::new(History::init(Connection::open_in_memory()?, "pc")?);
        let timestamp = OffsetDateTime::from_unix_timestamp_nanos(1_750_000_000_123_000_000)?;
        let local = timestamp.to_offset(UtcOffset::local_offset_at(timestamp)?);
        journal.record((timestamp, "Step 1 · test".into()));
        let (h, m, s) = local.to_hms();
        let expected = format!("{h:02}:{m:02}:{s:02}.123  Step 1 · test");
        assert_eq!(journal.events[0], expected);
        journal.reload();
        assert_eq!(journal.events[0], expected);
        assert_eq!(journal.history.recent()?[0].0, timestamp);
        Ok(())
    }

    #[test]
    fn volume_persists_per_device_across_sessions() -> Result<()> {
        let mut first = History::init(Connection::open_in_memory()?, "first")?;
        assert_eq!(first.volume()?, None);
        first.save_volume(30)?;
        first.select(0)?;
        assert_eq!(first.volume()?, Some(30));
        first.save_volume(0)?;
        let second = History::init(first.db, "second")?;
        assert_eq!(second.volume()?, None);
        second.save_volume(100)?;
        assert_eq!(History::init(second.db, "first")?.volume()?, Some(0));
        Ok(())
    }

    #[test]
    fn sessions_and_lessons() -> Result<()> {
        let mut h = History::init(Connection::open_in_memory()?, "pc")?;
        let first = h.session;
        h.append(&(OffsetDateTime::now_utc(), "You: test".into()))?;
        h.learn("tip")?;
        h.select(0)?;
        assert!(h.memory()?.is_empty());
        assert_eq!(h.lessons()?.len(), 1);
        h.select(first)?;
        let h = History::init(h.db, "pc")?;
        assert_eq!(h.memory()?, ["You: test"]);
        for n in 0..55 {
            h.append(&(OffsetDateTime::now_utc(), format!("Step {n}")))?;
        }
        assert_eq!(h.memory()?.first().unwrap(), "You: test");
        h.forget(h.lessons()?[0].0)?;
        assert!(h.lessons()?.is_empty());
        h.learn("tip")?;
        let h = History::init(h.db, "other")?;
        assert!(h.lessons()?.is_empty() && h.memory()?.is_empty());
        Ok(())
    }
}
