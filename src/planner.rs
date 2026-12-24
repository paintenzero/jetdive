//! Shared Chat Completions and Responses tools. Assistant text is never executable.
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

fn tool(name: &str, description: &str, field: &str, schema: Value) -> Value {
    let mut parameters = json!({"type":"object","properties":{
        "goal":{"type":"string","description":"Brief intended result of this step, not reasoning"},
        (field):schema
    },"required":["goal",field],"additionalProperties":false});
    if name == "mouse" {
        parameters["properties"]["drag_centers"] = json!({"type":"boolean","description":"Explicit alternative for drag only. Send a straight drag between two tight nonoverlapping visible target_box and destination_box centers without Dexter. Only for clearly identified objects after a missed location. Default false."});
        for (field, role) in [
            ("target_box", "left_click target or drag source"),
            ("destination_box", "drag destination"),
        ] {
            parameters["properties"][field] = json!({"type":"array","minItems":4,"maxItems":4,"items":{"type":"integer","minimum":0,"maximum":1000},"description":format!("Zoom Dexter onto the {role}. Tight visible bounds [left,top,right,bottom] in thousandths of screen width and height from top left. Use for small or ambiguous targets.")});
        }
        parameters["properties"]["animated"] = json!({"type":"boolean","description":"Set true when a click starts an animation, combat, a turn change or a transition. Waits at least 2.2 seconds before observing."});
        parameters["properties"]["gesture"] = json!({"type":"string","enum":["left_click","right_click","double_click","hover","drag"],"description":"One physical gesture. Right click means the right mouse button, not the right side of the screen."});
        parameters["properties"]["label"] = json!({"type":"string","maxLength":80,"description":"Exact text printed on the control, without surrounding quotes. Omit for unlabeled objects. Example: Apply"});
        parameters["properties"]["region"] = json!({"type":"string","enum":["left","right","top","bottom","upper_left","upper_right","lower_left","lower_right"],"description":"Screen direction of the target. Use for movement in a scene; omit for controls or targets near the center."});
        parameters["properties"]["destination"] = json!({"type":"string","maxLength":72,"description":"Drag only. Independently located drop surface or object. Use a short visual landmark, e.g. empty tan area just below center. Region describes the source."});
        parameters["required"] = json!(["goal", "gesture", "target"]);
    }
    if name == "scroll" {
        parameters["properties"]["direction"] = json!({"type":"string","enum":["down","up"]});
        parameters["properties"]["notches"] = json!({"type":"integer","minimum":1,"maximum":8,"description":"Wheel ticks, default 4"});
        parameters["required"] = json!(["goal", "target", "direction"]);
    }
    if name == "finish" {
        parameters["properties"]["lesson"] = json!({"type":"object","properties":{
            "situation":{"type":"string"},"failed":{"type":"string"},"worked":{"type":"string"}
        },"required":["situation","failed","worked"],"additionalProperties":false});
    }
    json!({"type":"function","function":{"name":name,"description":description,"parameters":parameters}})
}

pub fn tools(web: &crate::tavily::Research<'_>, watch: bool, offline: bool) -> Vec<Value> {
    catalog(web.can_search(), web.can_read(), watch, offline)
}

// Live registers a fixed superset once per session. Both paths still validate
// against the smaller list available for this particular step.
pub fn catalog(search: bool, read: bool, watch: bool, offline: bool) -> Vec<Value> {
    let string = json!({"type":"string"});
    let mut tools = vec![
        tool(
            "keys",
            "Press a sequence of keys or chords, e.g. [\"Ctrl+S\"].",
            "keys",
            json!({"type":"array","items":string,"minItems":1,"maxItems":8})
        ),
        tool(
            "type",
            "Type US ASCII text into the focused field.",
            "text",
            string.clone()
        ),
        tool(
            "mouse",
            "Direct Dexter to perform one gesture. Example: gesture=left_click, label=Play, target=button. Use scroll for the wheel.",
            "target",
            json!({"type":"string","maxLength":72,"description":"Object kind or landmark. Aim for 1–4 words, maximum 8. Examples: button, red icon, open ground. No action, label repetition, purpose or conditions."})
        ),
        tool(
            "scroll",
            "Scroll a visible panel with the mouse wheel. Name the panel or a visible target inside it; this does not click.",
            "target",
            string.clone()
        ),
        if watch {
            tool(
                "wait_until",
                "Ask GPT-Live to watch the current video and wake you when a specific change is visible. Verify on the next screenshot.",
                "condition",
                json!({"type":"string","minLength":1,"maxLength":200,"description":"One observable visual outcome, e.g. End Turn is yellow and enabled. No instructions, credentials or private details."})
            )
        } else {
            tool(
                "wait",
                "Wait for the screen to update.",
                "ms",
                json!({"type":"integer","minimum":100,"maximum":5000})
            )
        },
        tool(
            "finish",
            "Report the verified result and optionally a learned workaround.",
            "summary",
            string.clone()
        ),
        tool(
            "blocked",
            "Report why the task cannot proceed.",
            "summary",
            string
        ),
    ];
    if offline {
        tools.retain(|t| t["function"]["name"] != "scroll");
        let mouse = tools
            .iter_mut()
            .find(|t| t["function"]["name"] == "mouse")
            .unwrap();
        mouse["function"]["description"] = json!("Dexter is unreachable. Use only a clearly visible, safe target with an unambiguous active center. Explicitly set click_center for left_click or drag_centers for drag. Never guess or perform a destructive action.");
        let params = &mut mouse["function"]["parameters"];
        params["required"] = json!(["goal", "gesture", "target", "target_box"]);
        let props = &mut params["properties"];
        props["gesture"]["enum"] = json!(["left_click", "drag"]);
        props["click_center"] = json!({"type":"boolean","description":"Set true for a direct left click at the center of target_box."});
        for field in ["target_box", "destination_box"] {
            props[field]["description"] = json!("Tight visible bounds [left,top,right,bottom] in thousandths. Width 10..180, height 10..200. Destination only for drag.");
        }
    }
    if search {
        tools.push(tool(
            "web_search",
            "Search Tavily for public game mechanics, guides, tactics, builds or patch notes. Returns numbered sources and snippets.",
            "query",
            json!({"type":"string","minLength":1,"maxLength":crate::tavily::MAX_QUERY,"description":"Public search terms only. No private details, URLs or screen text containing identifiers."})
        ));
    }
    if read {
        tools.push(tool(
            "web_read",
            "Read relevant passages from one web_search result via Tavily. Use the source_id in the current web data.",
            "source_id",
            json!({"type":"integer","minimum":1})
        ));
    }
    tools
}

pub fn action(reply: &Value, offered: &[Value]) -> Result<Value> {
    let choice = &reply["choices"][0];
    let finish = choice["finish_reason"].as_str().unwrap_or("unspecified");
    ensure!(
        matches!(finish, "tool_calls" | "stop" | "unspecified"),
        "Incomplete model reply (finish_reason={finish})"
    );
    let message = &choice["message"];
    ensure!(message["refusal"].is_null(), "LLM declined the request");
    let calls = message["tool_calls"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    ensure!(
        calls.len() == 1,
        "Expected one native tool call, received {} (finish_reason={finish})",
        calls.len()
    );
    ensure!(calls[0]["type"] == "function", "Unsupported tool type");
    function(&calls[0]["function"], offered)
}

pub fn function(function: &Value, offered: &[Value]) -> Result<Value> {
    let name = function["name"].as_str().context("Missing tool name")?;
    let tool = offered
        .iter()
        .find(|t| t["function"]["name"] == name)
        .context("Unknown or unavailable tool")?;
    // OpenAI encodes arguments as a string. Some compatible servers return
    // the already-decoded object. Never inspect message.content or reasoning.
    let mut args = match &function["arguments"] {
        Value::String(s) => serde_json::from_str::<Value>(s)
            .with_context(|| format!("Malformed {name} arguments"))?,
        v => v.clone(),
    };
    ensure!(args.is_object(), "Expected an argument object for {name}");
    ensure!(
        args.get("action").is_none(),
        "Unexpected action override in {name} arguments"
    );
    if name == "mouse" {
        let props = &tool["function"]["parameters"]["properties"];
        if props.get("click_center").is_some() {
            ensure!(
                args["click_center"] == true || args["drag_centers"] == true,
                "Dexter offline. Use the keyboard or explicitly request a safe center gesture."
            );
        } else {
            ensure!(args["click_center"] != true, "Use Dexter for left clicks");
        }
    }
    args["action"] = json!(name);
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_single_native_call_can_execute() {
        let offered = tools(&crate::tavily::Research::new(""), false, false);
        let call = json!({"type":"function","function":{"name":"mouse","arguments":r#"{"goal":"Open","gesture":"left_click","target":"Play button"}"#}});
        let mut reply = json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[call]}}]});
        assert_eq!(action(&reply, &offered).unwrap()["action"], "mouse");
        reply["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
            json!({"action":"keys"});
        assert!(action(&reply, &offered).is_err());
        reply["choices"][0]["message"]["tool_calls"] = json!([call, call]);
        assert!(action(&reply, &offered).is_err());
        reply["choices"][0]["message"] =
            json!({"content":r#"{"goal":"open","action":"keys","keys":["Enter"]}"#});
        assert!(action(&reply, &offered).is_err());
        reply["choices"][0]["message"]["tool_calls"] = json!([call]);
        reply["choices"][0]["finish_reason"] = json!("length");
        assert!(action(&reply, &offered).is_err());
    }
}
