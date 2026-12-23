//! One record per Chat Completions reply. Never infer billing from log text.
use crate::config::Config;
use eframe::egui;
use rusqlite::{params, Connection, Result};
use serde_json::Value;

pub struct Call {
    model: String,
    input: Option<i64>,
    output: Option<i64>,
    total: Option<i64>,
    cached: Option<i64>,
    reasoning: Option<i64>,
    usd: Option<f64>,
    estimated: bool,
}

impl Call {
    pub fn from_reply(reply: &Value, cfg: &Config) -> Self {
        let usage = &reply["usage"];
        let count = |v: &Value| v.as_i64().filter(|n| *n >= 0);
        let input = count(&usage["prompt_tokens"]).or_else(|| count(&usage["input_tokens"]));
        let output = count(&usage["completion_tokens"]).or_else(|| count(&usage["output_tokens"]));
        let total = count(&usage["total_tokens"]).or_else(|| input?.checked_add(output?));
        // Cache hits and reasoning are already included in the parent counts.
        let cached = count(&usage["prompt_tokens_details"]["cached_tokens"]);
        let reasoning = count(&usage["completion_tokens_details"]["reasoning_tokens"]);
        let cost = &usage["cost"];
        let billed = cost
            .as_f64()
            .or_else(|| cost.as_str()?.parse().ok())
            .filter(|v| v.is_finite() && *v >= 0.);
        let usd = billed.or_else(|| {
            let (a, b) = (
                cfg.llm_input_usd_per_million?,
                cfg.llm_output_usd_per_million?,
            );
            let price = (input? as f64 * a + output? as f64 * b) / 1_000_000.;
            (a >= 0. && b >= 0. && price.is_finite()).then_some(price)
        });
        Self {
            model: reply["model"].as_str().unwrap_or(&cfg.llm_model).to_owned(),
            input,
            output,
            total,
            cached,
            reasoning,
            usd,
            estimated: billed.is_none() && usd.is_some(),
        }
    }

    pub fn summary(&self) -> String {
        let tokens = self
            .total
            .map_or_else(|| "tokens unknown".into(), |n| format!("{n} tokens"));
        format!("{tokens} · {}", price(self.usd, self.estimated, false))
    }
}

fn price(usd: Option<f64>, estimated: bool, partial: bool) -> String {
    let Some(value) = usd else {
        return "cost unknown".into();
    };
    let estimate = if estimated { "~" } else { "" };
    let suffix = if partial { " (partial)" } else { "" };
    let amount = if value == 0. {
        "$0.00".into()
    } else if value < 0.000001 {
        "<$0.000001".into()
    } else {
        format!("${value:.6}")
    };
    format!("{estimate}{amount}{suffix}")
}

#[derive(Default)]
struct Totals {
    calls: i64,
    input: Option<i64>,
    output: Option<i64>,
    tokens: Option<i64>,
    cached: Option<i64>,
    reasoning: Option<i64>,
    usd: Option<f64>,
    estimated: bool,
    unpriced: i64,
    unmetered: i64,
}

#[derive(Default)]
pub struct Tracker {
    prompt_id: i64,
    selected: usize,
    totals: [Totals; 3],
}

impl Tracker {
    pub fn init(db: &Connection) -> Result<()> {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS llm_usage(
            id INTEGER PRIMARY KEY, prompt_id INTEGER NOT NULL REFERENCES events(id),
            created INTEGER NOT NULL DEFAULT (unixepoch()), model TEXT NOT NULL,
            input INTEGER, output INTEGER, tokens INTEGER, cached INTEGER, reasoning INTEGER,
            usd REAL, estimated INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS usage_prompt ON llm_usage(prompt_id);",
        )
    }

    pub fn begin(&mut self, prompt_id: i64) {
        self.prompt_id = prompt_id;
        self.totals[0] = Totals::default();
    }

    pub fn add(&mut self, db: &Connection, c: Call) -> Result<()> {
        db.execute("INSERT INTO llm_usage(prompt_id,model,input,output,tokens,cached,reasoning,usd,estimated)
                    VALUES(?,?,?,?,?,?,?,?,?)", params![self.prompt_id,c.model,c.input,c.output,c.total,c.cached,c.reasoning,c.usd,c.estimated])?;
        for stats in &mut self.totals {
            stats.calls += 1;
            stats.unpriced += i64::from(c.usd.is_none());
            stats.unmetered += i64::from(c.total.is_none());
            stats.estimated |= c.estimated;
            if let Some(cost) = c.usd {
                *stats.usd.get_or_insert(0.) += cost;
            }
            for (counter, value) in [
                (&mut stats.input, c.input),
                (&mut stats.output, c.output),
                (&mut stats.tokens, c.total),
                (&mut stats.cached, c.cached),
                (&mut stats.reasoning, c.reasoning),
            ] {
                if let Some(v) = value {
                    *counter.get_or_insert(0) += v;
                }
            }
        }
        Ok(())
    }

    pub fn load(&mut self, db: &Connection, session: i64) -> Result<()> {
        self.prompt_id = db.query_row(
            "SELECT coalesce(max(id),0) FROM events WHERE session=? AND line LIKE 'You: %'",
            [session],
            |r| r.get(0),
        )?;
        let mut query=db.prepare("SELECT count(*),sum(input),sum(output),sum(tokens),sum(cached),sum(reasoning),sum(usd),
            coalesce(max(estimated),0),count(*)-count(usd),count(*)-count(tokens)
            FROM llm_usage u JOIN events e ON u.prompt_id=e.id JOIN sessions s ON e.session=s.id
            WHERE s.target=(SELECT target FROM sessions WHERE id=?1)
            AND (?2=2 OR (?2=1 AND e.session=?1) OR (?2=0 AND u.prompt_id=?3))")?;
        for (index, stats) in self.totals.iter_mut().enumerate() {
            *stats = query.query_row(params![session, index as i64, self.prompt_id], |row| {
                Ok(Totals {
                    calls: row.get(0)?,
                    input: row.get(1)?,
                    output: row.get(2)?,
                    tokens: row.get(3)?,
                    cached: row.get(4)?,
                    reasoning: row.get(5)?,
                    usd: row.get(6)?,
                    estimated: row.get(7)?,
                    unpriced: row.get(8)?,
                    unmetered: row.get(9)?,
                })
            })?;
        }
        Ok(())
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.strong("LLM");
            for (i, label) in ["Task", "Session", "All sessions"].iter().enumerate() {
                ui.selectable_value(&mut self.selected, i, *label);
            }
        });
        let s = &self.totals[self.selected];
        if s.calls == 0 {
            ui.weak("No LLM replies tracked yet");
            return;
        }
        let number = |n: Option<i64>| n.map_or_else(|| "—".to_owned(), |v| v.to_string());
        let partial = if s.unmetered > 0 && s.tokens.is_some() {
            " (partial)"
        } else {
            ""
        };
        ui.strong(format!("{} tokens{partial} · {}",number(s.tokens),price(s.usd,s.estimated,s.unpriced>0)))
            .on_hover_text("USD. ~ means estimated from configured rates. Partial totals exclude replies with missing usage data.");
        ui.small(format!(
            "{} in · {} out · {} calls",
            number(s.input),
            number(s.output),
            s.calls
        ));
        if s.cached.unwrap_or(0) > 0 || s.reasoning.unwrap_or(0) > 0 {
            ui.small(format!(
                "Included: {} cached · {} reasoning",
                number(s.cached),
                number(s.reasoning)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::History;
    use serde_json::json;
    use time::OffsetDateTime;

    #[test]
    fn charges_and_usage_details() {
        let cfg = Config {
            llm_input_usd_per_million: Some(1.),
            llm_output_usd_per_million: Some(2.),
            ..Default::default()
        };
        let mut reply = json!({"usage":{"prompt_tokens":100,"completion_tokens":20,
            "prompt_tokens_details":{"cached_tokens":50},"completion_tokens_details":{"reasoning_tokens":5}}});
        let call = Call::from_reply(&reply, &cfg);
        assert_eq!(
            (call.total, call.cached, call.reasoning),
            (Some(120), Some(50), Some(5))
        );
        assert!(call.estimated && call.usd == Some(0.00014));
        reply["usage"]["cost"] = json!(0.0);
        let free = Call::from_reply(&reply, &cfg);
        assert!(!free.estimated && free.usd == Some(0.0));
        assert!(Call::from_reply(&json!({}), &cfg).usd.is_none());
    }

    #[test]
    fn persistence_and_scope() -> anyhow::Result<()> {
        let mut h = History::init(Connection::open_in_memory()?, "pc")?;
        let mut tracker = Tracker::default();
        let first = h.session;
        let cfg = Config::default();
        for i in 1..=2 {
            h.append(&(OffsetDateTime::now_utc(), format!("You: test {i}")))?;
            tracker.begin(h.db.last_insert_rowid());
            tracker.add(
                &h.db,
                Call::from_reply(&json!({"usage":{"total_tokens":i*10,"cost":"0.001"}}), &cfg),
            )?;
        }
        tracker.add(&h.db, Call::from_reply(&json!({}), &cfg))?;
        assert_eq!(tracker.totals[0].tokens, Some(20));
        assert_eq!(tracker.totals[1].usd, Some(0.002));
        h.select(0)?;
        let mut restored = Tracker::default();
        restored.load(&h.db, h.session)?;
        assert_eq!(restored.totals[1].calls, 0);
        assert_eq!(restored.totals[2].calls, 3);
        restored.load(&h.db, first)?;
        assert_eq!(restored.totals[0].tokens, Some(20));
        assert_eq!(restored.totals[1].tokens, Some(30));
        assert_eq!(restored.totals[1].unpriced, 1);
        let other = History::init(h.db, "another-pc")?;
        restored.load(&other.db, other.session)?;
        assert_eq!(restored.totals[2].calls, 0);
        Ok(())
    }
}
