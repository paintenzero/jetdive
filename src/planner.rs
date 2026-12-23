//! Native OpenAI Chat Completions tools. Assistant text is never executable.
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

fn tool(name: &str, description: &str, field: &str, schema: Value) -> Value {
    let mut parameters = json!({"type":"object","properties":{
        "goal":{"type":"string","description":"Brief intended result of this step, not reasoning"},
        (field):schema
    },"required":["goal",field],"additionalProperties":false});
    if name == "mouse" {
        parameters["properties"]["gesture"] = json!({"type":"string","enum":["left_click","right_click","double_click","hover","drag"],"description":"One physical gesture. Right click means the right mouse button, not the right side of the screen."});
        parameters["properties"]["label"] = json!({"type":"string","maxLength":80,"description":"Exact text printed on the control, without surrounding quotes. Omit for unlabeled objects. Example: Apply"});
        parameters["properties"]["region"] = json!({"type":"string","enum":["left","right","top","bottom","upper_left","upper_right","lower_left","lower_right"],"description":"Screen direction of the target. Use for movement in a scene; omit for controls or targets near the center."});
        parameters["properties"]["destination"] = json!({"type":"string","maxLength":72,"description":"Short visible drop target only for drag. Example: blue folder"});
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

pub fn tools() -> Value {
    let string = json!({"type":"string"});
    json!([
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
            "One simple gesture. Example: gesture=left_click, label=Play, target=button. Use scroll for the wheel.",
            "target",
            json!({"type":"string","maxLength":72,"description":"Object kind or landmark. Aim for 1–4 words, maximum 8. Examples: button, red icon, open ground. No action, label repetition, purpose or conditions."})
        ),
        tool(
            "scroll",
            "Scroll a visible panel with the mouse wheel. Name the panel or a visible target inside it; this does not click.",
            "target",
            string.clone()
        ),
        tool(
            "wait",
            "Wait for the screen to update.",
            "ms",
            json!({"type":"integer","minimum":100,"maximum":5000})
        ),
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
    ])
}

pub fn action(reply: &Value) -> Result<Value> {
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
    let function = &calls[0]["function"];
    let name = function["name"].as_str().context("Missing tool name")?;
    ensure!(
        matches!(
            name,
            "keys" | "type" | "mouse" | "scroll" | "wait" | "finish" | "blocked"
        ),
        "Unknown tool name"
    );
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
    args["action"] = json!(name);
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_single_native_call_can_execute() {
        let call = json!({"type":"function","function":{"name":"mouse","arguments":r#"{"goal":"Open","gesture":"left_click","target":"Play button"}"#}});
        let mut reply = json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[call]}}]});
        assert_eq!(action(&reply).unwrap()["action"], "mouse");
        reply["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
            json!({"action":"keys"});
        assert!(action(&reply).is_err());
        reply["choices"][0]["message"]["tool_calls"] = json!([call, call]);
        assert!(action(&reply).is_err());
        reply["choices"][0]["message"] =
            json!({"content":r#"{"goal":"open","action":"keys","keys":["Enter"]}"#});
        assert!(action(&reply).is_err());
        reply["choices"][0]["message"]["tool_calls"] = json!([call]);
        reply["choices"][0]["finish_reason"] = json!("length");
        assert!(action(&reply).is_err());
    }
}
