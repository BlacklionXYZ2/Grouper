//! `update_plan`: a thread's live checklist. The model sends the whole list on every
//! call; clients show the latest call's input pinned at the top of the thread.
//!
//! The tool touches nothing (no files, no network, no device), so it is added to every
//! thread in [`crate::thread::spawn_thread`], is never gated (see
//! [`crate::permission::UNGATED`]), and behaves the same on the hub and on devices. The
//! call and its result travel as ordinary `ToolCall` / `ToolResult` thread activity.

use async_trait::async_trait;
use core_protocol::ToolDef;
use serde_json::{Value, json};

use crate::{Tool, ToolOutput};

/// The tool's name. Clients look for this name; don't change it.
pub const UPDATE_PLAN: &str = "update_plan";
/// Most steps a plan may have.
pub const MAX_PLAN_ITEMS: usize = 30;
/// Longest `content` or `active_form`, in characters.
pub const MAX_PLAN_TEXT: usize = 200;

const STATUSES: &[&str] = &["pending", "in_progress", "completed"];

/// Check a plan and describe it: `Ok("Plan updated: 2 of 5 done.")`, or `Err(why)` in
/// words the model can act on.
pub fn check_plan(input: &Value) -> Result<String, String> {
    let Some(items) = input.get("items").and_then(Value::as_array) else {
        return Err("items is required: the whole plan as a list of {content, status, active_form?}".into());
    };
    if items.len() > MAX_PLAN_ITEMS {
        return Err(format!(
            "the plan has {} steps; the most is {MAX_PLAN_ITEMS}. Merge small steps",
            items.len()
        ));
    }
    let mut done = 0;
    let mut in_progress = 0;
    for (i, item) in items.iter().enumerate() {
        let n = i + 1;
        let Some(item) = item.as_object() else {
            return Err(format!("step {n} must be an object with content and status"));
        };
        let content = match item.get("content") {
            Some(Value::String(s)) if !s.trim().is_empty() => s,
            Some(Value::String(_)) | None | Some(Value::Null) => return Err(format!("step {n} needs a non-empty content")),
            Some(_) => return Err(format!("step {n}: content must be a string")),
        };
        if content.chars().count() > MAX_PLAN_TEXT {
            return Err(format!("step {n}: content is longer than {MAX_PLAN_TEXT} characters; shorten it"));
        }
        match item.get("status").and_then(Value::as_str) {
            Some("completed") => done += 1,
            Some("in_progress") => in_progress += 1,
            Some("pending") => {}
            _ => return Err(format!("step {n}: status must be one of {}", STATUSES.join(", "))),
        }
        match item.get("active_form") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if s.chars().count() > MAX_PLAN_TEXT => {
                return Err(format!("step {n}: active_form is longer than {MAX_PLAN_TEXT} characters; shorten it"));
            }
            Some(Value::String(_)) => {}
            Some(_) => return Err(format!("step {n}: active_form must be a string")),
        }
    }
    if in_progress > 1 {
        return Err(format!("{in_progress} steps are in_progress; mark at most one in_progress at a time"));
    }
    if items.is_empty() {
        return Ok("Plan cleared.".into());
    }
    Ok(format!("Plan updated: {done} of {} done.", items.len()))
}

pub struct UpdatePlan;

#[async_trait]
impl Tool for UpdatePlan {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: UPDATE_PLAN.into(),
            description: "Show the user your plan as a live checklist. Send the whole list every time; each call \
                          replaces the plan. Keep exactly one step in_progress while you work, and mark a step \
                          completed as soon as it's done. Never needs approval."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "items": {"type": "array", "maxItems": MAX_PLAN_ITEMS, "description": "The whole plan, in order", "items": {
                    "type": "object",
                    "properties": {
                        "content": {"type": "string", "description": "The step, imperative (\"Run the tests\")"},
                        "status": {"type": "string", "enum": STATUSES},
                        "active_form": {"type": "string", "description": "Optional present-tense label shown while the step is in progress (\"Running the tests\")"}
                    },
                    "required": ["content", "status"]
                }}
            }, "required": ["items"]}),
        }
    }

    async fn call(&self, input: Value) -> ToolOutput {
        match check_plan(&input) {
            Ok(text) => ToolOutput::ok(text),
            Err(why) => ToolOutput::err(format!("Plan not updated: {why}.")),
        }
    }
}

