//! Tools for models without tool calling (D-111): the tools are described in the system prompt,
//! the model calls one by answering with a fenced JSON block, and the history is sent back as
//! plain text, which every chat template takes.
//!
//! One call per answer. What comes before the block is the model's text; the block is the call.
//! A block that names no tool is text; one that names a tool but can't be read goes back to the
//! model as a refused call, never a guessed one.

use serde_json::{Value, json};

/// The system prompt's tool section, for these tool definitions (`{name, description, input_schema}`).
pub(crate) fn instructions(definitions: &[Value]) -> String {
    let mut text = String::from(
        "## Tools\n\nYou can call tools. To call one, end your answer with one fenced JSON block, and \
         nothing after it:\n\n```json\n{\"tool\": \"<name>\", \"arguments\": { ... }}\n```\n\nCall one \
         tool per answer; its result comes back in the next message. When you need no tool, answer \
         without a block.\n\nThe tools:\n",
    );
    for definition in definitions {
        text.push_str(&format!(
            "\n- `{}`: {}\n  arguments (JSON Schema): {}\n",
            definition["name"].as_str().unwrap_or_default(),
            definition["description"].as_str().unwrap_or_default(),
            definition["input_schema"]
        ));
    }
    text
}

/// Rewrites rendered Chat Completions messages as plain text: each tool call becomes the JSON
/// block the model would have written, each result a user message naming its call, and
/// neighbouring messages of one role are joined.
pub(crate) fn flatten(messages: &mut Vec<Value>) {
    let mut out: Vec<Value> = Vec::new();
    for message in messages.drain(..) {
        let (role, content) = match message["role"].as_str() {
            Some("assistant") => {
                let mut text = message["content"].as_str().unwrap_or_default().to_string();
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    let arguments: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap_or("{}"))
                        .unwrap_or(json!({}));
                    let block = json!({ "tool": call["function"]["name"], "arguments": arguments });
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(&format!("```json\n{block}\n```"));
                }
                ("assistant", text)
            }
            Some("tool") => (
                "user",
                format!(
                    "[Result of your tool call {}]\n{}",
                    message["tool_call_id"].as_str().unwrap_or_default(),
                    message["content"].as_str().unwrap_or_default()
                ),
            ),
            Some(role @ ("user" | "system")) if message["content"].is_string() => (
                if role == "user" { "user" } else { "system" },
                message["content"].as_str().unwrap_or_default().to_string(),
            ),
            Some(_) => {
                out.push(message.clone());
                continue;
            }
            None => continue,
        };
        match out.last_mut() {
            Some(last) if last["role"] == role && last["content"].is_string() => {
                let joined = format!("{}\n\n{content}", last["content"].as_str().unwrap_or_default());
                last["content"] = json!(joined);
            }
            _ => out.push(json!({ "role": role, "content": content })),
        }
    }
    *messages = out;
}

/// What ends an answer.
#[derive(Debug, PartialEq)]
pub(crate) enum Ending {
    /// A call: `(text before it, tool, arguments)`.
    Call(String, String, Value),
    /// A block that names a tool but isn't a call that can be read: `(text before it, the tool
    /// if its name could be found, why)`. It goes back to the model to write again (D-111).
    Broken(String, Option<String>, String),
}

/// The call at the end of an answer, if it ends with a fenced block. Fences count only at the
/// start of a line: a JSON string can't hold a raw newline, so a fence inside the arguments (a
/// README's code block, say) never starts one. `None`: the answer is text.
///
/// Small models also stop without the closing fence, or write it right after the last brace: a
/// block still open at the end of the answer is read the same way when it holds an object.
pub(crate) fn parse(answer: &str) -> Option<Ending> {
    let trimmed = answer.trim_end();
    let fences: Vec<usize> =
        trimmed.match_indices("```").map(|(at, _)| at).filter(|at| starts_line(trimmed, *at)).collect();
    let (last, earlier) = fences.split_last()?;
    if *last + 3 == trimmed.len() {
        let open = *earlier.last()?;
        return call(&trimmed[..open], block(&trimmed[open + 3..*last]));
    }
    // An even number of fences: every block was closed, and what follows the last is prose.
    if fences.len() % 2 == 0 {
        return None;
    }
    let rest = &trimmed[*last + 3..];
    let block = block(rest.strip_suffix("```").unwrap_or(rest));
    let mut values = serde_json::Deserializer::from_str(block).into_iter::<Value>();
    let closed_early =
        matches!(values.next(), Some(Ok(_))) && block[values.byte_offset()..].trim_start().starts_with("```");
    if !block.starts_with('{') || closed_early {
        return None;
    }
    call(&trimmed[..*last], block)
}

/// What a fenced block holds, without its language.
fn block(fenced: &str) -> &str {
    fenced.trim_start_matches("json").trim()
}

/// Reads the block that ends an answer as a call; `before` is the text before it.
fn call(before: &str, block: &str) -> Option<Ending> {
    let before = before.trim_end().to_string();
    let value: Value = match serde_json::from_str(block) {
        Ok(value) => value,
        Err(err) if block.contains("\"tool\"") => {
            return Some(Ending::Broken(before, named(block), format!("the call isn't valid JSON ({err})")));
        }
        Err(_) => return None,
    };
    let Some(tool) = value["tool"].as_str() else {
        if value.get("tool").is_some() {
            return Some(Ending::Broken(before, None, "`tool` isn't a tool's name".into()));
        }
        return None;
    };
    let arguments = match value.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(arguments) => arguments.clone(),
    };
    Some(Ending::Call(before, tool.to_string(), arguments))
}

/// Whether only spaces or tabs come between the start of `at`'s line and `at`.
fn starts_line(text: &str, at: usize) -> bool {
    text[..at].rsplit('\n').next().is_some_and(|line| line.chars().all(|c| c == ' ' || c == '\t'))
}

/// The tool a broken block names, if it can be found: `"tool": "<name>"`.
fn named(block: &str) -> Option<String> {
    let after = block.split_once("\"tool\"")?.1.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    Some(after.split_once('"')?.0.to_string()).filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_at_the_end_is_read_and_anything_else_is_text() {
        let call = |before: &str, tool: &str, args: Value| Some(Ending::Call(before.into(), tool.into(), args));
        let answer = "Let me look.\n\n```json\n{\"tool\": \"read_file\", \"arguments\": {\"path\": \"a.rs\"}}\n```\n";
        assert_eq!(parse(answer), call("Let me look.", "read_file", json!({ "path": "a.rs" })));
        assert_eq!(parse("```\n{\"tool\": \"list_dir\"}\n```"), call("", "list_dir", json!({})));
        assert_eq!(parse("Done. No tools needed."), None);
        assert_eq!(parse("```json\n{\"path\": \"a.rs\"}\n```"), None, "no tool: text");
        assert_eq!(parse("```sh\ncargo run\n```"), None, "a code block: text");
        assert_eq!(parse("```json\n{\"tool\": \"x\"}\n```\nand more after"), None, "a call ends the answer");
    }

    #[test]
    fn a_call_whose_closing_fence_is_missing_or_on_the_last_line_is_still_read() {
        let block = "{\"tool\": \"list_dir\", \"arguments\": {\"path\": \".\"}}";
        let call = Some(Ending::Call("Ok.".into(), "list_dir".into(), json!({ "path": "." })));
        assert_eq!(parse(&format!("Ok.\n```json\n{block}")), call, "no closing fence");
        assert_eq!(parse(&format!("Ok.\n```json\n{block}```")), call, "closed on the call's own line");
        let after_code = parse(&format!("```sh\nls\n```\nOk.\n```json\n{block}"));
        assert!(matches!(after_code, Some(Ending::Call(..))), "a closed block before it: {after_code:?}");
        let content = json!({ "tool": "write_file", "arguments": { "path": "a.md", "content": "\n```sh\nls\n```\n" } });
        assert!(matches!(parse(&format!("```json\n{content}")), Some(Ending::Call(_, _, args))
            if args == content["arguments"]));
        // Cut inside the call: it goes back to be written again.
        let Some(Ending::Broken(_, tool, _)) = parse("Ok.\n```json\n{\"tool\": \"list_dir\", \"argu") else { panic!() };
        assert_eq!(tool.as_deref(), Some("list_dir"));
        for text in [
            "```sh\ncargo run",
            "```json\n{\"path\": \"a.rs\"}",
            "```json\n{\"tool\": \"x\"}```\nand more after",
            "```json\n{\"a\": 1}\n```\nSet \"tool\" to a name.",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    #[test]
    fn a_fence_inside_the_arguments_is_part_of_them() {
        let content = "# Demo\n\n```sh\ncargo run\n```\n";
        let call = json!({ "tool": "write_file", "arguments": { "path": "README.md", "content": content } });
        let answer = format!("Writing it.\n\n```json\n{call}\n```");
        assert_eq!(
            parse(&answer),
            Some(Ending::Call(
                "Writing it.".into(),
                "write_file".into(),
                json!({ "path": "README.md", "content": content })
            ))
        );
        // Pretty-printed too: the fences in the string still don't start a line.
        let answer = format!("```json\n{}\n```", serde_json::to_string_pretty(&call).unwrap());
        assert!(matches!(parse(&answer), Some(Ending::Call(_, tool, _)) if tool == "write_file"));
    }

    #[test]
    fn a_block_that_names_a_tool_but_cant_be_read_is_broken_not_text() {
        let answer = "On it.\n```json\n{\"tool\": \"read_file\", \"arguments\": {\"path\": \"a.rs\"}\n```";
        let Some(Ending::Broken(before, tool, why)) = parse(answer) else { panic!("{:?}", parse(answer)) };
        assert_eq!((before.as_str(), tool.as_deref()), ("On it.", Some("read_file")));
        assert!(why.contains("isn't valid JSON"), "{why}");
        let Some(Ending::Broken(_, None, why)) = parse("```json\n{\"tool\": 3}\n```") else { panic!() };
        assert!(why.contains("`tool`"), "{why}");
        assert_eq!(parse("```json\n{not json}\n```"), None, "no tool named: text");
    }

    #[test]
    fn the_history_goes_back_as_text_with_each_call_as_its_block() {
        let mut messages = vec![
            json!({ "role": "system", "content": "sys" }),
            json!({ "role": "user", "content": "go" }),
            json!({ "role": "assistant", "content": "Looking.", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" } }] }),
            json!({ "role": "tool", "tool_call_id": "c1", "content": "fn main() {}" }),
            json!({ "role": "user", "content": "and?" }),
        ];
        flatten(&mut messages);
        assert_eq!(messages.len(), 4, "{messages:#?}");
        assert_eq!(
            messages[2]["content"],
            "Looking.\n\n```json\n{\"arguments\":{\"path\":\"a.rs\"},\"tool\":\"read_file\"}\n```"
        );
        assert_eq!(messages[3]["role"], "user");
        assert_eq!(messages[3]["content"], "[Result of your tool call c1]\nfn main() {}\n\nand?");
        assert!(messages.iter().all(|m| m.get("tool_calls").is_none()));
        let parsed = parse(messages[2]["content"].as_str().unwrap());
        assert!(
            matches!(parsed, Some(Ending::Call(_, tool, _)) if tool == "read_file"),
            "what goes back reads as the call it was"
        );
    }

    #[test]
    fn the_instructions_list_every_tool_with_its_schema() {
        let text =
            instructions(&[json!({ "name": "exec", "description": "Run.", "input_schema": { "type": "object" } })]);
        assert!(text.contains("- `exec`: Run.") && text.contains(r#"{"type":"object"}"#), "{text}");
    }
}
