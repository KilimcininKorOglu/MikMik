use serde_json::{json, Value};
use std::sync::Arc;

use super::{Runtime, TodoItem, ToolOutput};
use crate::api::ToolDef;

const FULL_DESCRIPTION: &str = include_str!("../../assets/todo_write_full_prompt.txt");

const LEAN_DESCRIPTION: &str = "Create and update a task list for the current session. The list is rendered to the user as your working plan.\n\n- Each todo has `content`, `status` (\"pending\" | \"in_progress\" | \"completed\"), and `activeForm` (present-tense label shown while in progress).\n- Send the full list each call; it replaces the previous one.\n- Keep one item `in_progress` at a time and mark it `completed` when done.";

pub fn description(model: &str) -> &'static str {
    if crate::model::full_prompt(model) {
        FULL_DESCRIPTION
    } else {
        LEAN_DESCRIPTION
    }
}

pub fn input_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "todos": {
                "description": "The updated todo list",
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "content": {"type": "string", "minLength": 1},
                        "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                        "activeForm": {"type": "string", "minLength": 1}
                    },
                    "required": ["content", "status", "activeForm"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["todos"],
        "additionalProperties": false
    })
}

pub fn def(model: &str) -> ToolDef {
    ToolDef {
        name: "TodoWrite".into(),
        description: description(model).into(),
        input_schema: input_schema(),
        defer_loading: true,
    }
}

pub async fn execute(rt: Arc<Runtime>, input: Value) -> ToolOutput {
    let Some(todos) = input.get("todos").and_then(Value::as_array) else {
        return ToolOutput::err("todos is required");
    };
    let new_todos: Vec<TodoItem> = match serde_json::from_value(Value::Array(todos.clone())) {
        Ok(items) => items,
        Err(error) => return ToolOutput::err(error.to_string()),
    };
    let all_done = new_todos.iter().all(|todo| todo.status == "completed");
    let old_todos = {
        let mut slot = rt.todos.lock().unwrap_or_else(|error| error.into_inner());
        std::mem::replace(&mut *slot, if all_done { Vec::new() } else { new_todos.clone() })
    };
    let count = new_todos.len();
    let mut output = ToolOutput::ok(
        "Todos have been modified successfully. Ensure that you continue to use the todo list to track your progress. Please proceed with the current tasks if applicable",
    )
    .with_summary(format!("{count} todos"));
    output.result = Some(json!({"oldTodos": old_todos, "newTodos": new_todos}));
    output
}

pub fn render(todos: &[TodoItem]) -> String {
    if todos.is_empty() {
        return "No todos. Use TodoWrite to create a task list.".to_string();
    }
    todos
        .iter()
        .map(|t| {
            let box_ = match t.status.as_str() {
                "completed" => "[x]",
                "in_progress" => "[~]",
                _ => "[ ]",
            };
            format!("{box_} {}", t.content)
        })
        .collect::<Vec<_>>()
        .join("\n")
}
