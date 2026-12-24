//! Managed GPT-Live Responses delegation. Only a completed, correlated
//! function call can request work. Never interpret streamed text as a command.
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

pub(crate) const MODEL: &str = "gpt-6-luna";

pub(super) fn delegation() -> Value {
    let function = |name, description| {
        json!({
            "type":"function", "name":name, "description":description, "strict":true,
            "parameters":{"type":"object","properties":{},"required":[],"additionalProperties":false}
        })
    };
    let mut tools = vec![
        function("inspect_desktop", "Begin a spoken desktop request or correction. Get the first screenshot before choosing any action."),
        function("stop_task", "Stop the current task at the caller's request."),
        function("watch_ready", "Signal a pending visual wait without any keyboard or mouse input.")
    ];
    for tool in crate::planner::catalog(true, true, true, false) {
        let mut f = tool["function"].clone();
        f["type"] = json!("function");
        f["strict"] = json!(false);
        if f["name"] == "mouse" {
            f["parameters"]["properties"]["click_center"] = json!({"type":"boolean","description":"Only when Dexter is offline, explicitly select a safe left click at the center of target_box."});
        }
        tools.push(f);
    }
    let instructions = format!("{}\n\nLIVE PROTOCOL (takes precedence): You are the desktop planner. For EVERY new spoken desktop task, screen question or correction first call inspect_desktop exactly once, even if an old screen is visible. Never take action from prior tasks. After each screenshot choose ONE currently enabled tool, including finish or blocked. Never ask for a second inspection. After a terminal result or rejection marked END respond only with ACK and no tool. For a stop request call stop_task. For a silent visual watch notification without a spoken request call watch_ready only. For general conversation answer briefly in the caller's language without tools.",crate::agent::SYSTEM);
    json!({
        "type":"responses",
        "responses":{"model": MODEL, "instructions": instructions, "tools": tools,
            "parallel_tool_calls":false, "tool_choice":"auto"}
    })
}

#[derive(Debug, PartialEq)]
pub(super) enum Action {
    Desktop,
    Stop,
    Watch,
    Step(Value),
    Invalid,
}

struct Turn {
    response: String,
    calls: Vec<(String, Action)>,
    done: bool,
    cancelled: bool,
    decision: Option<tokio::sync::oneshot::Sender<Value>>,
}

#[derive(Default)]
pub(super) struct Responses {
    turns: HashMap<String, Turn>,
    seen_calls: HashSet<String>,
    delegations: HashSet<String>,
    pending: HashMap<String, String>,
    outbound: VecDeque<Value>,
}

impl Responses {
    pub fn begin(&mut self, id: &str, response: &str) -> bool {
        if id.trim().is_empty() || response.trim().is_empty() || !self.delegations.insert(id.into())
        {
            return false;
        }
        self.start_response(id, response, None);
        true
    }

    fn start_response(
        &mut self,
        id: &str,
        response: &str,
        decision: Option<tokio::sync::oneshot::Sender<Value>>,
    ) {
        self.turns.insert(
            id.into(),
            Turn {
                response: response.into(),
                calls: vec![],
                done: false,
                cancelled: false,
                decision,
            },
        );
    }

    pub fn event(&mut self, envelope: &Value) -> Option<&'static str> {
        let id = envelope["delegation_id"].as_str()?;
        let event = &envelope["event"];
        let turn = self.turns.get_mut(id)?;
        if turn.done {
            return None;
        }
        match event["type"].as_str()? {
            "response.created" => {
                let response = event["response"]["id"].as_str()?;
                if turn.response.is_empty() && !response.trim().is_empty() {
                    turn.response = response.into();
                }
                if turn.response != response {
                    self.turns.remove(id);
                    return Some("Luna response ID changed. No input sent.");
                }
            }
            "response.output_item.done" => {
                let item = &event["item"];
                if turn.response.is_empty() || item["type"] != "function_call" {
                    return None;
                }
                let call = item["call_id"].as_str()?.trim();
                if call.is_empty() || !self.seen_calls.insert(call.into()) {
                    return None;
                }
                let action = if !item["status"].is_null() && item["status"] != "completed" {
                    Action::Invalid
                } else if turn.decision.is_some() {
                    Action::Step(item.clone())
                } else if item["arguments"]
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    == Some(json!({}))
                {
                    match item["name"].as_str() {
                        Some("inspect_desktop") => Action::Desktop,
                        Some("stop_task") => Action::Stop,
                        Some("watch_ready") => Action::Watch,
                        _ => Action::Invalid,
                    }
                } else {
                    Action::Invalid
                };
                turn.calls.push((call.into(), action));
            }
            "response.completed" => {
                if turn.response.is_empty() || event["response"]["id"] != turn.response {
                    self.turns.remove(id);
                    return Some("Luna returned an unmatched response. No input sent.");
                }
                turn.done = true;
                if let Some(tx) = turn.decision.take() {
                    turn.cancelled |= tx.is_closed();
                    if let Some((call, action)) = self.take(id) {
                        if let Action::Step(function) = action {
                            if tx.send(function).is_ok() {
                                self.pending.insert(id.to_owned(), call);
                                return None;
                            }
                        }
                        self.result(&call, "Request ended or incomplete.");
                    }
                } else if turn.cancelled {
                    self.take(id);
                }
            }
            "response.failed" | "response.incomplete" | "response.cancelled" => {
                self.turns.remove(id);
                return Some("Luna did not finish its response. No action taken for this step.");
            }
            _ => {}
        }
        None
    }

    pub fn inspect(&mut self, id: &str, call: String) {
        self.pending.insert(id.into(), call);
    }

    // One screenshot answers exactly one outstanding function. The next
    // response has a new response ID but retains the original delegation ID.
    pub fn step(&mut self, id: &str, output: Value, decision: tokio::sync::oneshot::Sender<Value>) {
        let Some(call) = self.pending.remove(id) else {
            return;
        };
        if decision.is_closed() {
            self.result(&call, "Task cancelled.");
            return;
        }
        self.start_response(id, "", Some(decision));
        self.output(&call, output);
        self.resume();
    }

    pub fn end(&mut self, id: &str) {
        if let Some(call) = self.pending.remove(id) {
            self.result(&call, "Task ended. Wait for the app's spoken result.");
        }
        self.cancel(id);
    }

    pub fn ready(&self, id: &str) -> bool {
        self.turns.get(id).is_none_or(|t| t.done)
    }

    // A local stop must not wait for Luna. Drain any outstanding function
    // calls without letting their later results enter the planner.
    pub fn cancel(&mut self, id: &str) {
        if let Some(turn) = self.turns.get_mut(id) {
            turn.cancelled = true;
            turn.decision.take();
            if turn.done {
                self.take(id);
            }
        }
    }

    pub fn take(&mut self, id: &str) -> Option<(String, Action)> {
        let mut turn = self.turns.remove(id)?;
        if !turn.cancelled && turn.done && turn.calls.len() == 1 {
            return turn.calls.pop();
        }
        if !turn.calls.is_empty() {
            for (call, _) in turn.calls {
                self.output(
                    &call,
                    json!("END. Rejected. Request cancelled or ambiguous. Respond only with ACK."),
                );
            }
            self.resume();
        }
        None
    }

    fn output(&mut self, call: &str, result: Value) {
        self.outbound
            .push_back(json!({"type":"response.item.create",
            "event_id":format!("evt_{:x}",rand::random::<u128>()),
            "item":{"type":"function_call_output","call_id":call,"output":result}}));
    }

    fn resume(&mut self) {
        self.outbound.push_back(json!({"type":"response.create",
            "event_id":format!("evt_{:x}",rand::random::<u128>())}));
    }

    pub fn result(&mut self, call: &str, result: &str) {
        self.output(call, json!(format!("END. {result} Respond only with ACK.")));
        self.resume();
    }

    pub fn next(&mut self) -> Option<Value> {
        self.outbound.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    fn pending() -> (Responses, oneshot::Receiver<Value>) {
        let mut r = Responses::default();
        assert!(r.begin("d", "first"));
        assert!(!r.begin("d", "replay"));
        r.event(&json!({"delegation_id":"d","event":{"type":"response.completed","response":{"id":"first"}}}));
        assert!(r.take("d").is_none());
        r.inspect("d", "inspection".into());
        let (tx, rx) = oneshot::channel();
        r.step("d", json!([{"type":"input_image","image_url":"test"}]), tx);
        assert_eq!(r.next().unwrap()["item"]["call_id"], "inspection");
        assert_eq!(r.next().unwrap()["type"], "response.create");
        r.event(&json!({"delegation_id":"d","event":{"type":"response.created","response":{"id":"second"}}}));
        (r, rx)
    }

    fn action(call: &str) -> Value {
        json!({"delegation_id":"d","event":{"type":"response.output_item.done","item":{"type":"function_call","status":"completed","call_id":call,"name":"keys","arguments":r#"{"goal":"New tab","keys":["Ctrl+T"]}"#}}})
    }

    fn complete(id: &str) -> Value {
        json!({"delegation_id":"d","event":{"type":"response.completed","response":{"id":id}}})
    }

    #[test]
    fn step_requires_completion_and_keeps_the_call_for_its_result() {
        let (mut r, mut rx) = pending();
        r.event(&action("k"));
        r.event(&action("k"));
        assert!(rx.try_recv().is_err());
        r.event(&complete("second"));
        let function = rx.try_recv().unwrap();
        let tools = crate::planner::catalog(false, false, true, false);
        assert_eq!(
            crate::planner::function(&function, &tools).unwrap()["keys"],
            json!(["Ctrl+T"])
        );
        assert!(
            crate::planner::function(&json!({"name":"web_search","arguments":"{}"}), &tools)
                .is_err()
        );
        r.end("d");
        assert_eq!(r.next().unwrap()["item"]["call_id"], "k");
        assert_eq!(r.next().unwrap()["type"], "response.create");
        assert!(r.next().is_none());
    }

    #[test]
    fn late_ambiguous_and_mismatched_steps_cannot_send_input() {
        for case in ["stop", "multiple", "wrong_id"] {
            let (mut r, mut rx) = pending();
            if case == "stop" {
                r.end("d");
            }
            r.event(&action("k"));
            if case == "multiple" {
                r.event(&action("extra"));
            }
            r.event(&complete(if case == "wrong_id" {
                "first"
            } else {
                "second"
            }));
            assert!(matches!(
                rx.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ));
            if case != "wrong_id" {
                assert_eq!(r.next().unwrap()["item"]["call_id"], "k");
                if case == "multiple" {
                    assert_eq!(r.next().unwrap()["item"]["call_id"], "extra");
                }
                assert_eq!(r.next().unwrap()["type"], "response.create");
            }
            assert!(r.next().is_none());
        }
    }
}
